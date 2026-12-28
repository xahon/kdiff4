use std::any::Any;
use std::cell::Cell;
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender};
use std::time::Instant;

use raw_window_handle::HasWindowHandle;
use egui::{Key, KeyboardShortcut, Modifiers, RichText};
use kdiff4_protocol::{AiDevice, AiModel, AiState, AiStatus, Alignments, Change, Client, Command, Document, EolChoice, EolStyle, ErrorKind, Event, HeuristicOptions, HostMessage, InsetChoice, JobKind, JobProgress, Labels, MarkStatus, Navigation, OpenFiles, RequestId, Response};

use crate::{HandoffDocument, HandoffState, HandoffTab, LaunchEvent, OpenCompletion, OpenDocument, OpenRequest, RestartRequest};
use crate::animation;
use crate::bottom_controls::{bottom_switch, conflict_label, difference_label, SwitchPopup};
use crate::command_palette::{self, PaletteEntry, PaletteEvent, PaletteState};
use crate::config::{self, GuiConfig, TabIndentation, TabsConfig, ViewConfig};
use crate::conflict_popup::{self, ConflictPopup};
use crate::dialog_window::{self, DialogSpec, DialogWindows};
use crate::document_tabs;
use crate::editing::{self, Cursor, Edit, EditKey, Indentation, Lines, Motion, Position};
use crate::eol::{self, EolAnswer};
use crate::find::{self, FindEvent};
use crate::folding::{self, Folds};
use crate::fonts::{self, FontScan};
use crate::go_to_line::{self, GoToLineEvent};
use crate::icons::{self, Icon};
use crate::language::{self, Language, LanguageState};
use crate::mirror::{ConflictCounts, DeltaOutcome, DifferenceCounts, Mirror};
use crate::open_dialog::{self, FormAction, OpenForm};
use crate::overview;
use crate::panes::{self, PaneAction, PaneOptions, PaneState};
use crate::paths;
use crate::rows::{self, Rows};
use crate::scroll::ScrollMotion;
use crate::settings_dialog::{self, SettingsAction, SettingsDialog};
use crate::messages::{self, Messages, MessagesEvent};
use crate::shortcuts_dialog::{self, ShortcutsDialog};
use crate::source_header::{self, FileKind};
use crate::start_menu::{ShortcutError, ShortcutInstall};
use crate::text_view::{self, Caret};
use crate::theme;
use crate::ui_commands::{self, Group, UiCommand, hint_with_shortcut, OPEN_SHORTCUT, OPEN_TAB_SHORTCUT, RELOAD_SHORTCUT, SAVE_SHORTCUT, SAVE_AS_SHORTCUT, UNDO_SHORTCUT, REDO_SHORTCUT, MARK_LINES_SHORTCUT, MARK_FUNCTION_SHORTCUT, APPLY_ALIGNMENTS_SHORTCUT, CLEAR_ALIGNMENTS_SHORTCUT, HEURISTICS_SHORTCUT, HEURISTICS_INSIDE_SHORTCUT, RESOLVE_WITH_AI_SHORTCUT, EXIT_SHORTCUT, CLOSE_TAB_SHORTCUT, CLOSE_TAB_ALT_SHORTCUT, REOPEN_TAB_SHORTCUT, LEFT_TAB_SHORTCUT, RIGHT_TAB_SHORTCUT, MOVE_TAB_LEFT_SHORTCUT, MOVE_TAB_RIGHT_SHORTCUT, NEXT_TAB_SHORTCUT, PREVIOUS_TAB_SHORTCUT, SWITCH_SOURCE_HEADER_SHORTCUT, SETTINGS_SHORTCUT, FIND_SHORTCUT, REPLACE_SHORTCUT, FIND_NEXT_SHORTCUT, FIND_PREVIOUS_SHORTCUT, NEXT_CONFLICT_ALL_TABS_SHORTCUT, PREVIOUS_CONFLICT_ALL_TABS_SHORTCUT, GO_TO_LINE_SHORTCUT, MINIMAP_SHORTCUT, IGNORE_WHITESPACE_SHORTCUT, INDEPENDENT_SCROLL_SHORTCUT, FOLD_SHORTCUT, UNFOLD_SHORTCUT, FOLD_ALL_SHORTCUT, UNFOLD_ALL_SHORTCUT, KEYBOARD_SHORTCUTS_SHORTCUT, COMMAND_PALETTE_SHORTCUT, CHOOSE_SHORTCUTS, NAVIGATION_SHORTCUTS, VOID_TOGGLE_LABEL, VOID_TOGGLE_HINT, MINIMAP_TOGGLE_LABEL, MINIMAP_TOGGLE_HINT, OVERVIEW_TOGGLE_LABEL, OVERVIEW_TOGGLE_HINT, IGNORE_WHITESPACE_TOGGLE_LABEL, IGNORE_WHITESPACE_TOGGLE_HINT, INDEPENDENT_SCROLL_TOGGLE_LABEL, INDEPENDENT_SCROLL_TOGGLE_HINT};
use crate::heuristics_dialog::{self, HeuristicsAction, HeuristicsDialog};
use crate::inset_dialog::{self, InsetAnswer};
use crate::updater::{UpdateWindow, Updater};
use crate::window_frame;

const INSIDE_ALIGNMENT_HINT: &str = "Put the caret inside an applied alignment to align inside it";
const HEURISTICS_WITHOUT_AI_HINT: &str = "The local AI model is not downloaded. Uncheck \"Use AI\" to search without it.";
/// Distance of the find bar from the top right corner of the panes.
const FIND_BAR_MARGIN: egui::Vec2 = egui::vec2(24.0, 6.0);
const MESSAGES_HINT: &str = "Click to show all messages";
const UNSEEN_ERRORS_HINT: &str = "Errors since the Messages window was last open. Click to show them";
/// The space between the find bar and the Go to Line bar under it while both are open.
const FIND_BAR_GAP: f32 = 4.0;
const TOOLBAR_ICON_SIZE: f32 = 18.0;
/// Space between a toolbar button's icon and its label.
const TOOLBAR_ICON_GAP: f32 = 2.0;
const UNSAVABLE_HINT: &str = "Resolve every conflict before saving";
const ALIGNMENTS_CHANGED_HINT: &str = "Alignments changed: Apply Alignments (Ctrl+Y) compares the documents again";
pub const WINDOW_TITLE: &str = "Kdiff4";
pub const INITIAL_WINDOW_SIZE: [f32; 2] = [640.0, 190.0];
const OPEN_DIALOG_SETTLE_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(250);
const JOB_INDICATOR_DELAY: std::time::Duration = std::time::Duration::from_millis(150);
const EMPTY_WORKSPACE_OPEN_LABEL: &str = "Open Files...";

/// A save held back until the user chooses the output's line ending style.
#[derive(Debug, Clone, PartialEq, Eq)]
enum PendingSave {
    Save,
    SaveAs(PathBuf),
}

/// What a request in flight was for, so its response can be reported.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Pending {
    Open,
    Edit,
    LoadSource(Document),
    Reload,
    SetOutputPath,
    SetOutputEol,
    Save,
    Resync,
    /// Undo or redo; its delta moves the caret to the changed text.
    UndoRedo,
    /// Replace All, with the number of matches it replaces.
    ReplaceAll(usize),
    /// A choice for one region, which its delta keeps the caret in, or for every unresolved one.
    Choose(Option<usize>),
    ChooseEverywhere(kdiff4_protocol::Revision, Document),
    /// A move to the next or previous difference or conflict; becomes `Navigated` when the current region moved.
    Navigate(Navigation),
    Navigated,
    /// A click on a gutter: makes its region current and scrolls there like a jump, keeping the caret where the click put it.
    SelectRegion,
    ComparisonOptions,
    /// A mark, anchor, renumbering, removal or clearing of alignment marks.
    AlignmentEdit,
    ApplyAlignments,
    /// A request for the matches of the Heuristics Alignment window.
    HeuristicPropose,
    /// The heuristic alignments sent, the alignment they were limited to, and whether to auto-resolve remaining conflicts with AI after applying.
    HeuristicApply(Vec<Vec<std::ops::Range<usize>>>, Option<u32>, bool),
    /// Local AI resolving one region (`Some`) or all unresolved conflicts (`None`).
    AiResolve(Option<usize>),
    /// Local AI load/unload/status query.
    AiControl,
    /// A request for the fold ranges of the documents.
    FoldRanges,
    /// A request for the syntax highlight spans of the documents.
    SyntaxHighlights,
    /// A request for the sticky header scopes of the documents.
    Scopes,
    /// Cancels a running long host job.
    Cancel,
}

/// A message under the panes: the differences found on open and reload, or the outcome of the last save, reload or path change.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Status {
    text: String,
    is_error: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CloseConfirmation {
    Tab(usize),
    Window,
}


/// Reports the tab outcome back to a waiting CLI launcher, either for one tab or once every tab of a multi-file launch has closed.
enum TabCompletion {
    Single { request_id: String, sender: Sender<bool> },
    Batch(Arc<Mutex<BatchCompletion>>),
}


struct BatchCompletion {
    request_id: String,
    remaining: usize,
    all_ok: bool,
    sender: Option<Sender<bool>>,
}


impl TabCompletion {
    fn request_id(&self) -> String {
        match self {
            Self::Single { request_id, .. } => request_id.clone(),
            Self::Batch(batch) => batch.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).request_id.clone(),
        }
    }

    fn batch_failed(&self) -> bool {
        match self {
            Self::Single { .. } => false,
            Self::Batch(batch) => !batch.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).all_ok,
        }
    }

    fn finish(self, success: bool) {
        match self {
            Self::Single { sender, .. } => {
                let _ = sender.send(success);
            }
            Self::Batch(batch) => {
                let mut guard = batch.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                guard.all_ok &= success;
                guard.remaining = guard.remaining.saturating_sub(1);
                if guard.remaining == 0
                    && let Some(sender) = guard.sender.take()
                {
                    let _ = sender.send(guard.all_ok);
                }
            }
        }
    }
}


/// What the engine was asked for one kind of analysis of a tab's documents: fold ranges, syntax highlights or sticky header scopes.
#[derive(Debug, Default)]
struct DocumentAnalysis {
    /// The request in flight; one at a time.
    request: Option<RequestId>,
    /// The language the session was last asked for; `None` asks again for every document.
    language: Option<String>,
    /// D changed since it was last asked for.
    output_stale: bool,
}


impl DocumentAnalysis {
    /// The documents to ask for now, noted as asked: every one when the session or its language is new, D after it changed. `None` while a request is in flight or nothing changed.
    fn take_documents(&mut self, language: &str) -> Option<Vec<Document>> {
        if self.request.is_some() {
            return None;
        }
        let documents = if self.language.as_deref() != Some(language) {
            Document::ALL.to_vec()
        } else if self.output_stale {
            vec![Document::D]
        } else {
            return None;
        };
        self.language = Some(language.to_string());
        self.output_stale = false;
        Some(documents)
    }

    fn answered(&mut self, cause: Option<&RequestId>) {
        if cause.is_some() && cause == self.request.as_ref() {
            self.request = None;
        }
    }
}


struct DocumentTab {
    id: usize,
    completion: Option<TabCompletion>,
    canceled: Option<Arc<AtomicBool>>,
    required_output: Option<PathBuf>,
    saved_output: Option<PathBuf>,
    deferred_responses: Vec<Response>,
    client: Client,
    form: OpenForm,
    /// An error while opening the files for this tab.
    error: Option<String>,
    status: Option<Status>,
    engine_stopped: bool,
    mirror: Option<Mirror>,
    language: LanguageState,
    indentation_override: Option<Indentation>,
    detected_indentation: Cell<Option<(TabIndentation, Option<u8>)>>,
    panes: PaneState,
    pending: HashMap<RequestId, Pending>,
    /// The alignment a mark just completed that the documents disagree on, waiting for the user to say where to show it.
    inset_prompt: Option<InsetChoice>,
    /// The save waiting for the user to choose the output's line ending style.
    eol_prompt: Option<PendingSave>,
    /// The Heuristics Alignment window, while it is open.
    heuristics: Option<HeuristicsDialog>,
    folds: DocumentAnalysis,
    syntax: DocumentAnalysis,
    scopes: DocumentAnalysis,
    /// Latest progress event for a running host job on this tab.
    active_job: Option<JobProgress>,
    /// Start times of in-flight long host jobs, so slow jobs without progress yet still show a cancelable indicator.
    job_started: HashMap<RequestId, (JobKind, Instant)>,
    /// True once the user requested cancellation for the running host job.
    canceling_job: bool,
}


struct ClosedTab {
    id: usize,
    form: OpenForm,
    files: Option<OpenFiles>,
}


/// GUI configuration loaded before creating the main window so startup sizing and `KdiffApp` share one disk read.
pub(crate) struct StartupConfig {
    pub(crate) path: Option<PathBuf>,
    pub(crate) config: GuiConfig,
    pub(crate) writable: bool,
    pub(crate) migrated: bool,
}


/// A `Command::Open` sent for tab 0 before the window was created.
pub(crate) struct PreopenedRequest {
    pub(crate) id: RequestId,
    pub(crate) files: OpenFiles,
    pub(crate) started_at: Instant,
}


pub(crate) fn load_startup_config() -> StartupConfig {
    let path = config::default_config_path();
    let (config, writable, migrated) = match path.as_deref() {
        Some(path) => match config::load_with_status(path) {
            Ok(loaded) => (loaded.config, true, loaded.migrated),
            Err(error) => {
                log::error!("{error}");
                (GuiConfig::default(), false, false)
            }
        },
        None => {
            log::warn!("no per-user config directory; GUI settings won't be saved");
            (GuiConfig::default(), false, false)
        }
    };
    StartupConfig { path, config, writable, migrated }
}


pub struct KdiffApp {
    tab: DocumentTab,
    background: Vec<DocumentTab>,
    closed_tabs: Vec<ClosedTab>,
    tab_order: document_tabs::TabOrder,
    tab_drag: Option<document_tabs::TabDrag>,
    next_tab_id: usize,
    new_client: Box<dyn Fn() -> std::io::Result<Client>>,
    incoming: Option<Receiver<LaunchEvent>>,
    waiting_launches: VecDeque<OpenRequest>,
    preopened: Option<PreopenedRequest>,
    /// The owned Open dialog window, while it is open.
    open_dialog: Option<OpenForm>,
    /// Opens the Open dialog once any other blocking modal dialog closes.
    pending_open_dialog: bool,
    /// When a launch-triggered Open dialog started waiting for the main window to settle before opening its native viewport.
    open_dialog_wait_since: Option<Instant>,
    /// Whether the main window is waiting for a pending `Maximized(true)` command to take effect before centering a startup Open dialog.
    expect_maximized: bool,
    restart_sender: Option<Sender<RestartRequest>>,
    restart: Option<PathBuf>,
    close_tab_requested: bool,
    close_confirmation: Option<CloseConfirmation>,
    reveal_tab: bool,
    exiting: bool,
    success_blink_started_at: Option<f64>,
    config_path: Option<PathBuf>,
    config: GuiConfig,
    /// False when the config file failed to load, so the broken file is not overwritten.
    config_writable: bool,
    /// True when an older `gui.toml` schema version was migrated in memory and has not been written back yet.
    config_migrated: bool,
    window_enlarged: bool,
    /// Whether the window was told to leave its starting size and has not been seen doing so yet.
    window_settling: bool,
    restore_window_state: bool,
    window_placement_changed: bool,
    activate_window: bool,
    settings: Option<SettingsDialog>,
    font_scan: FontScan,
    /// The view settings currently applied to the egui context: the saved ones, or the settings dialog's draft.
    applied_view: Option<ViewConfig>,
    /// The corner radius last applied to the native window frame.
    frame_radius: Option<u8>,
    /// Whether the title bar theme was re-sent after the window first got focus.
    title_bar_refreshed: bool,
    /// The title last sent to the native window.
    window_title: String,
    updater: Updater,
    /// The Start menu shortcut being written, while PowerShell runs.
    shortcut_install: Option<ShortcutInstall>,
    dialogs: DialogWindows,
    /// The command palette, while it is open.
    palette: Option<PaletteState>,
    shortcuts_dialog: Option<ShortcutsDialog>,
    /// What the status bars and Open forms of all tabs said since the app started.
    messages: Messages,
    messages_open: bool,
    /// Wrap-around armed for F7 (`Some(true)`) or Shift+F7 (`Some(false)`) after hitting the boundary across all tabs.
    conflict_wrap_armed: Option<bool>,
    /// Animated contrast popup near the caret shown for F7/Shift+F7 boundary notices.
    conflict_popup: Option<ConflictPopup>,
    /// Shared lifecycle state of the local AI runtime and model in VRAM.
    ai_status: AiStatus,
}

impl DocumentTab {
    fn new(ctx: &egui::Context, id: usize, client: Client) -> Self {
        let repaint_ctx = ctx.clone();
        client.set_waker(Box::new(move || repaint_ctx.request_repaint()));
        Self {
            id,
            completion: None,
            canceled: None,
            required_output: None,
            saved_output: None,
            deferred_responses: Vec::new(),
            client,
            form: OpenForm::default(),
            error: None,
            status: None,
            engine_stopped: false,
            mirror: None,
            language: LanguageState::default(),
            indentation_override: None,
            detected_indentation: Cell::new(None),
            panes: PaneState::default(),
            pending: HashMap::new(),
            inset_prompt: None,
            eol_prompt: None,
            heuristics: None,
            folds: DocumentAnalysis::default(),
            syntax: DocumentAnalysis::default(),
            scopes: DocumentAnalysis::default(),
            active_job: None,
            job_started: HashMap::new(),
            canceling_job: false,
        }
    }

    /// The name the tab strip shows, without the mark of unsaved changes.
    fn title(&self) -> String {
        self.title_path()
            .as_deref()
            .and_then(Path::file_name)
            .map_or_else(|| "Open".to_string(), |name| name.to_string_lossy().into_owned())
    }

    fn is_blank(&self) -> bool {
        self.mirror.is_none() && self.pending.is_empty() && self.completion.is_none() && self.form == OpenForm::default()
    }

    fn is_canceled(&self) -> bool {
        self.canceled.as_ref().is_some_and(|flag| flag.load(Ordering::Acquire))
    }

    fn is_modified(&self) -> bool {
        self.mirror.as_ref().and_then(Mirror::output).is_some_and(|output| output.modified)
    }

    fn is_saving(&self) -> bool {
        self.pending.values().any(|kind| *kind == Pending::Save)
    }

    fn may_discard_work(&self) -> bool {
        self.is_modified() || self.pending.values().any(|kind| matches!(kind, Pending::Choose(_) | Pending::ChooseEverywhere(..) | Pending::Edit | Pending::UndoRedo | Pending::ReplaceAll(_)))
    }

    fn finish(&mut self) {
        if let Some(completion) = self.completion.take() {
            let merge = self.mirror.as_ref().is_some_and(|mirror| mirror.output().is_some());
            let saved = self.saved_output.as_ref().is_some_and(|path| self.required_output.as_ref().is_none_or(|required| required == path));
            let success = !self.engine_stopped && self.mirror.is_some()
                && (!(self.required_output.is_some() || merge) || (saved && !self.may_discard_work()));
            completion.finish(success);
        }
    }

    fn reopen_files(&self) -> Option<OpenFiles> {
        let Some(mirror) = &self.mirror else {
            return self.pending.values().any(|kind| *kind == Pending::Open).then(|| self.form.files()).flatten();
        };
        let a = mirror.document(Document::A)?;
        let b = mirror.document(Document::B)?;
        let c = mirror.document(Document::C);
        let allow_missing = [Some(a), Some(b), c]
            .into_iter()
            .flatten()
            .filter(|source| source.allow_missing)
            .map(|source| source.document.clone())
            .collect();
        Some(OpenFiles {
            a: a.path.clone(),
            b: b.path.clone(),
            c: c.map(|source| source.path.clone()),
            output: mirror.output().and_then(|output| output.path.clone()),
            labels: kdiff4_protocol::Labels { a: a.label.clone(), b: b.label.clone(), c: c.and_then(|source| source.label.clone()) },
            allow_missing,
        })
    }

    fn handoff_document(&self) -> Option<HandoffDocument> {
        if let Some(files) = self.reopen_files() {
            return Some(HandoffDocument::Open(files));
        }
        if self.is_blank() {
            return None;
        }
        if let Some(files) = self.form.files() {
            return Some(HandoffDocument::Open(files));
        }
        let (paths, labels) = self.form.prefill();
        (!paths.is_empty() || labels != Labels::default()).then_some(HandoffDocument::Prefill(paths, labels))
    }

    fn title_path(&self) -> Option<PathBuf> {
        self.mirror.as_ref().and_then(|mirror| {
            mirror.output().and_then(|output| output.path.clone())
                .or_else(|| mirror.document(Document::A).map(|text| text.path.clone()))
        }).or_else(|| self.form.path(Document::D).or_else(|| self.form.path(Document::A)))
    }

    fn comparison_paths(&self) -> Vec<PathBuf> {
        if let Some(mirror) = &self.mirror {
            let mut paths = Vec::with_capacity(4);
            if let Some(output) = mirror.output().and_then(|output| output.path.clone()) {
                paths.push(output);
            }
            for document in [Document::A, Document::B, Document::C] {
                if let Some(source) = mirror.document(document) {
                    paths.push(source.path.clone());
                }
            }
            return paths;
        }
        self.form.files().map(|files| source_header::open_files_paths(&files)).unwrap_or_default()
    }
}


impl KdiffApp {
    #[cfg(test)]
    pub fn new(ctx: &egui::Context, client: Client, new_client: impl Fn() -> std::io::Result<Client> + 'static) -> KdiffApp {
        Self::new_with_config(ctx, client, new_client, load_startup_config())
    }


    pub(crate) fn new_with_config(
        ctx: &egui::Context,
        client: Client,
        new_client: impl Fn() -> std::io::Result<Client> + 'static,
        startup_config: StartupConfig,
    ) -> KdiffApp {
        egui_extras::install_image_loaders(ctx);
        let StartupConfig { path: config_path, config, writable: config_writable, migrated: config_migrated } = startup_config;
        let view = config.view.clone();
        let mut app = KdiffApp {
            tab: DocumentTab::new(ctx, 0, client),
            background: Vec::new(),
            closed_tabs: Vec::new(),
            tab_order: document_tabs::TabOrder::new(0),
            tab_drag: None,
            next_tab_id: 1,
            new_client: Box::new(new_client),
            incoming: None,
            waiting_launches: VecDeque::new(),
            preopened: None,
            open_dialog: None,
            pending_open_dialog: false,
            open_dialog_wait_since: None,
            expect_maximized: false,
            restart_sender: None,
            restart: None,
            close_tab_requested: false,
            close_confirmation: None,
            reveal_tab: true,
            exiting: false,
            success_blink_started_at: None,
            config_path,
            config,
            config_writable,
            config_migrated,
            window_enlarged: false,
            window_settling: false,
            restore_window_state: false,
            window_placement_changed: false,
            activate_window: false,
            settings: None,
            font_scan: FontScan::default(),
            applied_view: None,
            frame_radius: None,
            title_bar_refreshed: false,
            window_title: WINDOW_TITLE.to_string(),
            updater: Updater::default(),
            shortcut_install: None,
            dialogs: DialogWindows::default(),
            palette: None,
            shortcuts_dialog: None,
            messages: Messages::default(),
            messages_open: false,
            conflict_wrap_armed: None,
            conflict_popup: None,
            ai_status: AiStatus::default(),
        };
        ctx.options_mut(|options| options.zoom_with_keyboard = false);
        app.apply_view(ctx, &view);
        app
    }


    pub(crate) fn install_preopened(&mut self, preopened: PreopenedRequest) {
        self.preopened = Some(preopened);
    }


    pub(crate) fn discard_unused_preopened(&mut self) {
        if let Some(preopened) = self.preopened.take() {
            self.cancel_unused_preopened(preopened);
        }
    }


    fn cancel_unused_preopened(&mut self, _preopened: PreopenedRequest) {
        let target = if self.tab.id == 0 {
            Some(&mut self.tab)
        } else {
            self.background.iter_mut().find(|tab| tab.id == 0)
        };
        if let Some(tab) = target {
            let _ = tab.client.send(Command::Cancel);
        }
    }


    pub(crate) fn drain_startup_messages(&mut self, ctx: &egui::Context) {
        self.drain_messages(ctx, true);
    }


    pub(crate) fn sync_startup_window_title(&mut self, cc: &eframe::CreationContext<'_>) {
        if self.tab.mirror.is_some()
            && let Some(window) = cc.winit_window()
        {
            let title = window_title(self.tab.mirror.as_ref());
            window.set_title(&title);
            self.window_title = title;
        }
    }


    pub fn restore_window(&mut self, cc: &eframe::CreationContext<'_>, plan: crate::window_placement::StartupWindowPlan) {
        if plan.enlarged {
            self.window_enlarged = true;
        }
        let Some(window) = cc.winit_window() else { return };
        let Some(saved) = &self.config.window else {
            if plan.enlarged {
                self.window_settling = true;
                if plan.maximized {
                    self.expect_maximized = true;
                    if let Some(monitor) = window.current_monitor().or_else(|| window.primary_monitor()) {
                        let bounds = monitor.size();
                        let scale = monitor.scale_factor() as f32;
                        let logical_size = crate::window_placement::default_size(Some(egui::vec2(bounds.width as f32, bounds.height as f32) / scale));
                        if (logical_size - plan.inner_size).abs().max_elem() >= 1.0 {
                            let physical = logical_size * scale;
                            let mut inner_size = window.inner_size();
                            inner_size.width = physical.x.round() as u32;
                            inner_size.height = physical.y.round() as u32;
                            let _ = window.request_inner_size(inner_size);
                            window.set_maximized(true);
                        }
                    }
                }
            }
            return;
        };
        self.window_enlarged = true;
        self.restore_window_state = true;
        let monitor = window.available_monitors().find(|monitor| {
            let pos = monitor.position();
            saved.monitor == Some([pos.x, pos.y])
        }).or_else(|| window.current_monitor()).or_else(|| window.primary_monitor());
        if let Some(monitor) = monitor {
            let mut position = monitor.position();
            let bounds = monitor.size();
            let scale = monitor.scale_factor() as f32;
            let size = saved.size_on_monitor(INITIAL_WINDOW_SIZE.into(), egui::vec2(bounds.width as f32, bounds.height as f32) / scale) * scale;
            if saved.monitor == Some([position.x, position.y]) && let Some([x, y]) = saved.position {
                position.x = x.clamp(position.x, position.x.saturating_add(bounds.width.saturating_sub(64) as i32));
                position.y = y.clamp(position.y, position.y.saturating_add(bounds.height.saturating_sub(64) as i32));
                window.set_outer_position(position);
            }
            let mut inner_size = window.inner_size();
            inner_size.width = size.x.round() as u32;
            inner_size.height = size.y.round() as u32;
            let _ = window.request_inner_size(inner_size);
        }
        // winit on Windows clears WindowFlags::MAXIMIZED when set_outer_position runs, so apply maximized afterwards.
        if saved.maximized {
            window.set_maximized(true);
            self.expect_maximized = true;
        }
    }


    pub fn connect_launches(&mut self, incoming: Receiver<LaunchEvent>, restart: Sender<RestartRequest>) {
        self.incoming = Some(incoming);
        self.restart_sender = Some(restart);
    }

    fn new_tab(&mut self, ctx: &egui::Context) -> std::io::Result<DocumentTab> {
        let client = (self.new_client)()?;
        let tab = DocumentTab::new(ctx, self.next_tab_id, client);
        self.next_tab_id += 1;
        Ok(tab)
    }

    fn activate_new_tab(&mut self, ctx: &egui::Context) -> bool {
        match self.new_tab(ctx) {
            Ok(tab) => {
                self.tab_drag = None;
                self.tab_order.push(tab.id);
                self.background.push(std::mem::replace(&mut self.tab, tab));
                self.tab_activated(ctx);
                true
            }
            Err(error) => {
                self.report_error(format!("Cannot start a new tab: {error}"));
                false
            }
        }
    }

    fn tab_activated(&mut self, ctx: &egui::Context) {
        self.dismiss_conflict_wrap();
        self.reveal_tab = true;
        surrender_focus(ctx);
        ctx.request_repaint();
    }


    fn dismiss_conflict_wrap(&mut self) {
        self.conflict_wrap_armed = None;
        self.conflict_popup = None;
    }


    fn tab_by_id(&self, id: usize) -> Option<&DocumentTab> {
        if id == self.tab.id {
            Some(&self.tab)
        } else {
            self.background.iter().find(|tab| tab.id == id)
        }
    }


    fn has_any_session(&self) -> bool {
        self.tab.mirror.is_some() || self.background.iter().any(|tab| tab.mirror.is_some())
    }

    fn activate_tab(&mut self, ctx: &egui::Context, id: usize) {
        if let Some(tab) = self.background.iter_mut().find(|tab| tab.id == id) {
            std::mem::swap(&mut self.tab, tab);
            self.tab_activated(ctx);
        }
    }

    fn switch_tab(&mut self, ctx: &egui::Context, forward: bool) {
        let ids: Vec<_> = self.tab_order.open_ids().collect();
        let current = ids.iter().position(|&id| id == self.tab.id).expect("Tabs: active tab is missing");
        let next = if self.view().stop_at_tab_ends {
            if forward { (current + 1).min(ids.len() - 1) } else { current.saturating_sub(1) }
        } else if forward {
            (current + 1) % ids.len()
        } else {
            (current + ids.len() - 1) % ids.len()
        };
        if next != current {
            self.activate_tab(ctx, ids[next]);
        }
    }

    fn move_active_tab(&mut self, ctx: &egui::Context, right: bool) {
        self.dismiss_conflict_wrap();
        let mut ids: Vec<_> = self.tab_order.open_ids().collect();
        let from = ids.iter().position(|&id| id == self.tab.id).expect("Tabs: active tab is missing");
        let to = if right { (from + 1).min(ids.len() - 1) } else { from.saturating_sub(1) };
        ids.swap(from, to);
        self.tab_order.set_open_order(ids);
        self.reveal_tab = true;
        ctx.request_repaint();
    }

    fn related_source_header_tab(&self, id: usize) -> Option<(usize, FileKind)> {
        let tabs: Vec<(usize, Vec<PathBuf>)> = self
            .tab_order
            .open_ids()
            .filter_map(|tab_id| self.tab_by_id(tab_id).map(|tab| (tab_id, tab.comparison_paths())))
            .collect();
        source_header::find_partner(&tabs, id)
    }

    fn switch_source_header(&mut self, ctx: &egui::Context) {
        if let Some((partner, _)) = self.related_source_header_tab(self.tab.id) {
            self.activate_tab(ctx, partner);
        }
    }

    fn place_tab_beside_related(&mut self, id: usize) {
        if let Some((partner, kind)) = self.related_source_header_tab(id) {
            let before = kind == FileKind::Source;
            if self.tab_order.move_beside(id, partner, before) {
                self.reveal_tab = true;
            }
        }
    }

    /// Activates the tab after the active one in the tab strip, or else the one before it, and returns the replaced tab. There must be another tab.
    fn replace_active_tab(&mut self) -> DocumentTab {
        let id = self.tab.id;
        let next = self.tab_order.open_ids().skip_while(|&tab| tab != id).nth(1)
            .or_else(|| self.tab_order.open_ids().rev().nth(1))
            .expect("Tabs: no replacement tab");
        let index = self.background.iter().position(|tab| tab.id == next).expect("Tabs: replacement tab is missing");
        let replacement = self.background.swap_remove(index);
        std::mem::replace(&mut self.tab, replacement)
    }

    fn close_tab(&mut self, ctx: &egui::Context, id: usize, discard: bool) {
        if self.background.is_empty() {
            return;
        }
        let index = self.background.iter().position(|tab| tab.id == id);
        if index.is_none() && id != self.tab.id {
            return;
        }
        let tab = index.map_or(&self.tab, |index| &self.background[index]);
        if tab.is_saving() {
            return;
        }
        if tab.may_discard_work() && !discard {
            self.close_confirmation = Some(CloseConfirmation::Tab(id));
            ctx.request_repaint();
            return;
        }
        let mut closed = if let Some(index) = index {
            self.background.swap_remove(index)
        } else {
            let closed = self.replace_active_tab();
            self.tab_activated(ctx);
            closed
        };
        closed.finish();
        let files = closed.reopen_files();
        self.closed_tabs.push(ClosedTab { id, form: closed.form, files });
        self.tab_drag = None;
        self.dismiss_conflict_wrap();
        self.tab_order.close(ctx, id);
    }

    fn reopen_tab(&mut self, ctx: &egui::Context) {
        let Some(closed) = self.closed_tabs.last() else { return };
        let client = match (self.new_client)() {
            Ok(client) => client,
            Err(error) => {
                self.report_error(format!("Cannot reopen tab: {error}"));
                return;
            }
        };
        let mut tab = DocumentTab::new(ctx, closed.id, client);
        let closed = self.closed_tabs.pop().expect("Tabs: no closed tab to reopen");
        self.tab_drag = None;
        self.tab_order.reopen(closed.id);
        tab.form = closed.form;
        self.background.push(std::mem::replace(&mut self.tab, tab));
        if let Some(files) = closed.files {
            self.tab.form.set_files(&files);
            self.open_files(files);
        }
        self.tab_activated(ctx);
    }

    fn exit(&mut self, ctx: &egui::Context, discard: bool) {
        if self.exiting {
            return;
        }
        let tabs = || std::iter::once(&self.tab).chain(&self.background);
        if tabs().any(DocumentTab::is_saving) {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            return;
        }
        if tabs().any(DocumentTab::may_discard_work) && !discard {
            self.close_confirmation = Some(CloseConfirmation::Window);
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
            ctx.request_repaint();
            return;
        }
        self.exiting = true;
        let all_cli_tabs = std::iter::once(&self.tab)
            .chain(&self.background)
            .all(|tab| tab.completion.is_some());
        let remembered = self.remembered_tabs();
        let restart = self.restart.take().map(|exe| self.build_restart_request(exe));
        let tabs = if !self.config.view.restore_tabs {
            TabsConfig::default()
        } else if all_cli_tabs {
            // A window that only served waiting CLI invocations should not wipe previously saved app tabs.
            self.config.tabs.clone()
        } else {
            remembered
        };
        let tabs_changed = tabs != self.config.tabs;
        self.config.tabs = tabs;
        if self.window_placement_changed || tabs_changed || self.config_migrated {
            self.save_config(false);
        }
        self.tab.finish();
        for tab in &mut self.background {
            tab.finish();
        }
        if let Some(restart) = restart && let Some(sender) = &self.restart_sender {
            let _ = sender.send(restart);
        }
        if discard || !ctx.input(|input| input.viewport().close_requested()) {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
    }

    fn tab_switch_blocked(&self) -> bool {
        self.close_confirmation.is_some() || self.open_dialog.is_some() || self.settings.is_some() || self.updater.update_window.is_some()
            || self.tab.inset_prompt.is_some() || self.tab.eol_prompt.is_some() || self.tab.heuristics.is_some() || self.shortcuts_dialog.is_some() || self.messages_open
    }

    fn show_close_confirmation(&mut self, ctx: &egui::Context) {
        let Some(confirmation) = self.close_confirmation else { return };
        let (title, message) = match confirmation {
            CloseConfirmation::Tab(_) => ("Close tab?", "This tab has unsaved merge changes."),
            CloseConfirmation::Window => ("Quit Kdiff4?", "There are unsaved merge changes in the open tabs."),
        };
        let spec = DialogSpec { id: "close_confirmation", title, width: 340.0, closable: true, resizable: None };
        let mut discard = false;
        let mut cancel = false;
        let closed = self.dialogs.show(ctx, &spec, |ui| {
            ui.label(message);
            ui.horizontal(|ui| {
                discard = ui.button("Discard Changes").clicked();
                cancel = ui.button("Cancel").clicked();
            });
        });
        if discard || cancel || closed {
            self.close_confirmation = None;
            if !discard && confirmation == CloseConfirmation::Window {
                self.restart = None;
            }
            ctx.request_repaint();
        }
        if discard {
            match confirmation {
                CloseConfirmation::Tab(id) => self.close_tab(ctx, id, true),
                CloseConfirmation::Window => self.exit(ctx, true),
            }
        }
    }

    #[cfg(test)]
    pub fn receive_startup_launches(&mut self, ctx: &egui::Context) {
        self.receive_launches(ctx, true);
    }


    pub(crate) fn receive_startup_events(&mut self, ctx: &egui::Context, mut events: Vec<LaunchEvent>) {
        if let Some(incoming) = self.incoming.as_ref() {
            events.extend(incoming.try_iter());
        }
        self.receive_events(ctx, events, true);
    }


    fn receive_launches(&mut self, ctx: &egui::Context, starting: bool) {
        let events: Vec<_> = self.incoming.as_ref().map(|incoming| incoming.try_iter().collect()).unwrap_or_default();
        self.receive_events(ctx, events, starting);
    }


    fn receive_events(&mut self, ctx: &egui::Context, events: Vec<LaunchEvent>, starting: bool) {
        let minimized = ctx.input(|input| input.viewport().minimized) == Some(true)
            || (starting && self.config.window.as_ref().is_some_and(|saved| saved.minimized));
        for event in events {
            match event {
                LaunchEvent::Handoff(state) => {
                    self.activate_window = true;
                    self.restore_handoff(ctx, state);
                }
                LaunchEvent::Request(request) => {
                    self.activate_window |= !starting
                        || matches!(request.document, OpenDocument::Prefill(..) | OpenDocument::Restore { .. })
                        || (matches!(request.document, OpenDocument::OpenDialog) && minimized);
                    if request.document == OpenDocument::OpenDialog {
                        self.handle_open_dialog_launch(request.completion);
                        continue;
                    }
                    self.waiting_launches.push_back(request);
                }
            }
        }
        while !self.tab_switch_blocked() {
            let Some(request) = self.waiting_launches.pop_front() else {
                break;
            };
            if request.completion.is_canceled() {
                continue;
            }
            let (on_close, canceled, on_dispatch) = match request.completion {
                OpenCompletion::TabClosed { request_id, result, canceled } => (Some((request_id, result)), Some(canceled), None),
                OpenCompletion::Dispatched { result } => (None, None, Some(result)),
            };
            if let OpenDocument::Restore { force } = request.document {
                let restored = self.restore_tabs(ctx, force);
                if let Some(completion) = on_close.map(|(_, result)| result).or(on_dispatch) {
                    let _ = completion.send(restored);
                }
                continue;
            }
            if let OpenDocument::OpenMany(mut list) = request.document {
                if list.is_empty() {
                    if let Some(completion) = on_close.map(|(_, result)| result).or(on_dispatch) {
                        let _ = completion.send(true);
                    }
                    continue;
                }
                source_header::order_open_files(&mut list);
                let batch = on_close.map(|(request_id, sender)| Arc::new(Mutex::new(BatchCompletion { request_id, remaining: 0, all_ok: true, sender: Some(sender) })));
                let mut first_id = None;
                let mut opened_ids = Vec::with_capacity(list.len());
                for files in list {
                    if !self.tab.is_blank() && !self.activate_new_tab(ctx) {
                        if let Some(batch) = &batch {
                            let mut guard = batch.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                            guard.all_ok = false;
                        }
                        break;
                    }
                    if let Some(batch) = &batch {
                        let mut guard = batch.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                        guard.remaining += 1;
                        self.tab.completion = Some(TabCompletion::Batch(batch.clone()));
                    }
                    self.tab.canceled = canceled.clone();
                    self.tab.required_output = files.output.clone();
                    self.tab.form.set_files(&files);
                    self.open_files(files);
                    first_id.get_or_insert(self.tab.id);
                    opened_ids.push(self.tab.id);
                }
                let opened = opened_ids.len();
                for id in opened_ids {
                    self.place_tab_beside_related(id);
                }
                if opened == 0
                    && let Some(batch) = batch
                {
                    let mut guard = batch.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                    if let Some(sender) = guard.sender.take() {
                        let _ = sender.send(false);
                    }
                }
                if let Some(first_id) = first_id {
                    if self.tab.id != first_id {
                        self.activate_tab(ctx, first_id);
                    } else {
                        self.reveal_tab = true;
                    }
                }
                if let Some(completion) = on_dispatch {
                    let _ = completion.send(opened > 0);
                }
                continue;
            }
            if !self.tab.is_blank() && !self.activate_new_tab(ctx) {
                if let Some(completion) = on_close.map(|(_, result)| result).or(on_dispatch) {
                    let _ = completion.send(false);
                }
                continue;
            }
            self.tab.completion = on_close.map(|(request_id, sender)| TabCompletion::Single { request_id, sender });
            self.tab.canceled = canceled;
            let dispatched = match request.document {
                OpenDocument::Open(files) => {
                    self.tab.required_output = files.output.clone();
                    self.tab.form.set_files(&files);
                    let dispatched = self.open_files(files);
                    self.place_tab_beside_related(self.tab.id);
                    dispatched
                }
                OpenDocument::Prefill(paths, labels) => {
                    for (document, path) in paths {
                        if document == Document::D {
                            self.tab.required_output = Some(path.clone());
                        }
                        self.tab.form.set_path(document, &path);
                    }
                    self.tab.form.set_labels(labels);
                    true
                }
                OpenDocument::OpenMany(_) | OpenDocument::Restore { .. } | OpenDocument::OpenDialog => false,
            };
            if let Some(completion) = on_dispatch {
                let _ = completion.send(dispatched);
            }
            self.reveal_tab = true;
        }
    }


    /// Collects all non-canceled open tabs (both app-opened and CLI-launched) so the updated executable can reopen them and stay connected to any waiting CLI launchers.
    fn build_restart_request(&mut self, exe: PathBuf) -> RestartRequest {
        let mut tabs = Vec::new();
        let mut active = 0usize;
        let mut failed_set = HashSet::new();
        let mut failed_requests = Vec::new();
        let mut keep_alive: Vec<Box<dyn Any + Send>> = Vec::new();
        let active_id = self.tab.id;
        let ids: Vec<usize> = self.tab_order.open_ids().collect();
        for id in ids {
            let tab = if id == active_id { Some(&mut self.tab) } else { self.background.iter_mut().find(|tab| tab.id == id) };
            let Some(tab) = tab else { continue };
            if tab.is_canceled() {
                tab.completion = None;
                continue;
            }
            let Some(document) = tab.handoff_document() else { continue };
            let completion = tab.completion.take();
            let request_id = completion.as_ref().map(TabCompletion::request_id);
            if let Some(id_str) = &request_id
                && completion.as_ref().is_some_and(TabCompletion::batch_failed)
                && failed_set.insert(id_str.clone())
            {
                failed_requests.push(id_str.clone());
            }
            if let Some(completion) = completion {
                keep_alive.push(Box::new(completion));
            }
            if id == active_id {
                active = tabs.len();
            }
            tabs.push(HandoffTab {
                document,
                required_output: tab.required_output.clone(),
                request_id,
            });
        }
        // Keep unread incoming and queued requests alive until `Server::hand_off` re-queues them for the updated window.
        if let Some(incoming) = self.incoming.take() {
            keep_alive.push(Box::new(incoming));
        }
        let queued = std::mem::take(&mut self.waiting_launches);
        if !queued.is_empty() {
            keep_alive.push(Box::new(queued));
        }
        RestartRequest::new(exe, tabs, active, failed_requests, keep_alive)
    }


    /// Reopens the tabs handed off from the previous window after an update restart and re-attaches waiting CLI launchers.
    fn restore_handoff(&mut self, ctx: &egui::Context, state: HandoffState) {
        enum GroupHandle {
            Single { request_id: String, sender: Option<Sender<bool>>, canceled: Arc<AtomicBool> },
            Batch { batch: Arc<Mutex<BatchCompletion>>, canceled: Arc<AtomicBool> },
        }
        let mut group_counts = vec![0usize; state.completions.len()];
        for tab in &state.tabs {
            if let Some(group) = tab.completion_group && let Some(count) = group_counts.get_mut(group) {
                *count += 1;
            }
        }
        let mut groups: Vec<GroupHandle> = state.completions
            .into_iter()
            .enumerate()
            .map(|(index, completion)| {
                if group_counts[index] > 1 || !completion.initial_ok {
                    let batch = Arc::new(Mutex::new(BatchCompletion {
                        request_id: completion.request_id,
                        remaining: 0,
                        all_ok: completion.initial_ok,
                        sender: Some(completion.result),
                    }));
                    GroupHandle::Batch { batch, canceled: completion.canceled }
                } else {
                    GroupHandle::Single {
                        request_id: completion.request_id,
                        sender: Some(completion.result),
                        canceled: completion.canceled,
                    }
                }
            })
            .collect();
        let mut opened = Vec::new();
        for restored in state.tabs {
            if !self.tab.is_blank() && !self.activate_new_tab(ctx) {
                if let Some(group) = restored.completion_group && let Some(GroupHandle::Batch { batch, .. }) = groups.get(group) {
                    let mut guard = batch.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                    guard.all_ok = false;
                }
                continue;
            }
            if let Some(group) = restored.completion_group && let Some(handle) = groups.get_mut(group) {
                match handle {
                    GroupHandle::Single { request_id, sender, canceled } => {
                        self.tab.completion = sender.take().map(|sender| TabCompletion::Single { request_id: request_id.clone(), sender });
                        self.tab.canceled = Some(canceled.clone());
                    }
                    GroupHandle::Batch { batch, canceled } => {
                        let mut guard = batch.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                        guard.remaining += 1;
                        self.tab.completion = Some(TabCompletion::Batch(batch.clone()));
                        self.tab.canceled = Some(canceled.clone());
                    }
                }
            }
            self.tab.required_output = restored.required_output;
            match restored.document {
                HandoffDocument::Open(files) => {
                    self.tab.form.set_files(&files);
                    self.open_files(files);
                }
                HandoffDocument::Prefill(paths, labels) => {
                    for (document, path) in paths {
                        self.tab.form.set_path(document, &path);
                    }
                    self.tab.form.set_labels(labels);
                }
            }
            opened.push(self.tab.id);
        }
        for handle in groups {
            if let GroupHandle::Batch { batch, .. } = handle {
                let mut guard = batch.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                if guard.remaining == 0 && let Some(sender) = guard.sender.take() {
                    let _ = sender.send(false);
                }
            }
        }
        if let Some(&id) = opened.get(state.active).or_else(|| opened.first()) && self.tab.id != id {
            self.activate_tab(ctx, id);
        }
        self.reveal_tab = true;
    }


    /// Acknowledges an argument-free launch at once and opens (or queues) the owned Open dialog in front of the main window.
    fn handle_open_dialog_launch(&mut self, completion: OpenCompletion) {
        if completion.is_canceled() {
            return;
        }
        if self.open_dialog.is_none() {
            if self.tab_switch_blocked() {
                self.pending_open_dialog = true;
            } else {
                self.open_dialog = Some(OpenForm::default());
                self.open_dialog_wait_since = Some(Instant::now());
            }
        }
        match completion {
            OpenCompletion::TabClosed { result, .. } | OpenCompletion::Dispatched { result } => {
                let _ = result.send(true);
            }
        }
    }


    /// Closes any tabs whose waiting CLI launcher stopped abnormally, without prompting to save or adding them to the reopen stack.
    fn close_canceled_tabs(&mut self, ctx: &egui::Context) {
        if self.exiting {
            return;
        }
        self.waiting_launches.retain(|request| !request.completion.is_canceled());
        let canceled_background: Vec<usize> = self.background
            .iter()
            .filter(|tab| tab.is_canceled() && !tab.is_saving())
            .map(|tab| tab.id)
            .collect();
        for id in canceled_background {
            if let Some(index) = self.background.iter().position(|tab| tab.id == id) {
                let mut closed = self.background.swap_remove(index);
                closed.completion = None;
                closed.canceled = None;
                if self.close_confirmation == Some(CloseConfirmation::Tab(id)) {
                    self.close_confirmation = None;
                }
                self.tab_drag = None;
                self.tab_order.close(ctx, id);
                ctx.request_repaint();
            }
        }
        if self.tab.is_canceled() && !self.tab.is_saving() {
            let id = self.tab.id;
            if self.background.is_empty() {
                self.close_confirmation = None;
                self.exit(ctx, true);
                return;
            }
            self.tab.completion = None;
            self.tab.canceled = None;
            let _closed = self.replace_active_tab();
            if self.close_confirmation == Some(CloseConfirmation::Tab(id)) {
                self.close_confirmation = None;
            }
            self.tab_drag = None;
            self.tab_order.close(ctx, id);
            self.tab_activated(ctx);
        }
    }


    /// The tabs to open again on the next start, in the order of the tab strip, and which of them is active: those that have files and no command line waiting for them. A path that is not Unicode can't be saved, so its tab is left out.
    fn remembered_tabs(&self) -> TabsConfig {
        let mut tabs = TabsConfig::default();
        for id in self.tab_order.open_ids() {
            let files = self.tab_by_id(id).filter(|tab| tab.completion.is_none() && !tab.is_canceled()).and_then(DocumentTab::reopen_files);
            let Some(files) = files else { continue };
            let saveable = [Some(&files.a), Some(&files.b), files.c.as_ref(), files.output.as_ref()]
                .into_iter()
                .flatten()
                .all(|path| path.to_str().is_some());
            if !saveable {
                continue;
            }
            if id == self.tab.id {
                tabs.active = tabs.open.len();
            }
            tabs.open.push(files);
        }
        tabs
    }

    /// Opens the tabs saved for the next launch (or for a legacy v0.25.x update restart when `force` is set), and activates the tab that was active. False when the setting is off (and not forced), none were saved, or none could be opened.
    fn restore_tabs(&mut self, ctx: &egui::Context, force: bool) -> bool {
        if !force && !self.config.view.restore_tabs {
            return false;
        }
        let tabs = if self.config.view.restore_tabs {
            self.config.tabs.clone()
        } else {
            std::mem::take(&mut self.config.tabs)
        };
        if tabs.open.is_empty() {
            return false;
        }
        if !self.config.view.restore_tabs {
            self.save_config(false);
        }
        let mut opened = Vec::new();
        for files in tabs.open {
            if !self.tab.is_blank() && !self.activate_new_tab(ctx) {
                break;
            }
            self.tab.required_output = files.output.clone();
            self.tab.form.set_files(&files);
            self.open_files(files);
            opened.push(self.tab.id);
        }
        if let Some(id) = opened.get(tabs.active).cloned() {
            self.activate_tab(ctx, id);
        }
        self.reveal_tab = true;
        !opened.is_empty()
    }


    fn enlarge_window(&mut self, ctx: &egui::Context) {
        if !self.window_enlarged {
            let monitor_size = ctx.input(|input| input.viewport().monitor_size);
            ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(crate::window_placement::default_size(monitor_size)));
            ctx.send_viewport_cmd(egui::ViewportCommand::Maximized(true));
            self.window_enlarged = true;
            self.window_settling = true;
            self.expect_maximized = true;
        }
    }

    /// Records where the main window is. Until the window got its working size it still has the small one it starts with, which is not the user's choice and is not recorded. The window reports that size for a frame or more after it was told to grow.
    fn record_window_placement(&mut self, viewport: &egui::ViewportInfo, pixels_per_point: f32, monitor: Option<[i32; 2]>) {
        if !self.window_enlarged {
            return;
        }
        if self.window_settling {
            let starting = viewport.inner_rect.is_none_or(|rect| (rect.size() - egui::Vec2::from(INITIAL_WINDOW_SIZE)).abs().max_elem() < 1.0);
            if starting && viewport.maximized != Some(true) {
                return;
            }
            self.window_settling = false;
        }
        let previous = self.config.window.clone();
        crate::window_placement::WindowPlacement::record(&mut self.config.window, viewport, pixels_per_point, monitor);
        self.window_placement_changed |= self.config.window != previous;
    }


    fn update_window_state(&mut self, ctx: &egui::Context, frame: &eframe::Frame) {
        if std::mem::take(&mut self.restore_window_state) {
            if let Some(saved) = &self.config.window {
                if saved.maximized {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Maximized(true));
                    self.expect_maximized = true;
                }
                if saved.minimized && !self.activate_window {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(true));
                }
            }
        } else if let Some(window) = frame.winit_window() {
            let monitor = window.current_monitor().map(|monitor| {
                let pos = monitor.position();
                [pos.x, pos.y]
            });
            let (viewport, pixels_per_point) = ctx.input(|input| (input.viewport().clone(), input.pixels_per_point));
            self.record_window_placement(&viewport, pixels_per_point, monitor);
        }
        if !self.window_enlarged && (self.open_dialog.is_some() || self.pending_open_dialog) {
            self.enlarge_window(ctx);
        }
        if self.activate_window {
            if ctx.input(|input| input.viewport().minimized == Some(true)) {
                ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
                ctx.request_repaint_after(std::time::Duration::from_millis(50));
            } else {
                ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
                self.activate_window = false;
            }
        }
    }

    /// Applies the theme, fonts and styles; reloads the font only when the family changed.
    fn apply_view(&mut self, ctx: &egui::Context, view: &ViewConfig) {
        if self.applied_view.as_ref().is_none_or(|applied| applied.theme != view.theme) {
            theme::apply_choice(ctx, view.theme.clone());
            self.title_bar_refreshed = false;
        }
        let family_changed = self.applied_view.as_ref().is_none_or(|applied| applied.font_family != view.font_family);
        if family_changed {
            let data = view.font_family.as_deref().and_then(|name| self.find_font(name));
            ctx.set_fonts(fonts::font_definitions(data));
            text_view::invalidate_font_cache(ctx);
        }
        theme::apply_style(ctx, view);
        self.applied_view = Some(view.clone());
    }

    fn find_font(&mut self, name: &str) -> Option<egui::FontData> {
        let scanned = self
            .font_scan
            .families()
            .and_then(|families| families.iter().find(|family| family.name == name))
            .map(|family| family.data.clone());
        let found = scanned.or_else(|| fonts::load_family(name));
        if found.is_none() {
            log::warn!("font family {name:?} is not installed; using the built-in font");
        }
        found
    }

    pub fn begin_startup_update_tasks(&mut self, ctx: &egui::Context) {
        self.updater.begin_startup_update_tasks(ctx, &self.config.updates, crate::update_check::release_url());
    }

    fn begin_shortcut_install(&mut self, ctx: &egui::Context) {
        if self.shortcut_install.is_some() {
            return;
        }
        let repaint_ctx = ctx.clone();
        self.shortcut_install = Some(ShortcutInstall::start(move || repaint_ctx.request_repaint()));
    }

    fn poll_shortcut_install(&mut self) {
        let Some(install) = self.shortcut_install.as_ref() else {
            return;
        };
        let Some(result) = install.poll() else {
            return;
        };
        self.shortcut_install = None;
        self.finish_shortcut_install(result);
    }

    fn finish_shortcut_install(&mut self, result: Result<PathBuf, ShortcutError>) {
        let text = match result {
            Ok(link) => format!("Kdiff4 is now in the Start menu.

Shortcut: {}", link.display()),
            Err(error) => {
                log::warn!("{error}");
                format!("Cannot add Kdiff4 to the Start menu: {error}")
            }
        };
        self.updater.update_window = Some(UpdateWindow::Message { title: "Start Menu Shortcut".to_string(), text });
    }

    fn show_update_window(&mut self, ctx: &egui::Context) {
        self.poll_shortcut_install();
        let previous = self.config.updates.clone();
        let has_unsaved_changes = self.tab.may_discard_work() || self.background.iter().any(DocumentTab::may_discard_work);
        self.updater.show(ctx, &mut self.dialogs, &mut self.config.updates, has_unsaved_changes);
        if self.config.updates != previous {
            self.save_config(false);
        }
        if let Some(exe) = self.updater.restart.take() {
            self.restart = Some(exe);
            self.exit(ctx, false);
        }
    }

    fn open_settings(&mut self, ctx: &egui::Context) {
        if self.settings.is_none() {
            self.font_scan.start(ctx);
            let options = self.tab.mirror.as_ref().map(Mirror::options);
            self.settings = Some(SettingsDialog::new(&self.config.view, options));
        }
    }

    fn close_settings(&mut self, ctx: &egui::Context, action: SettingsAction) {
        let dialog = match self.settings.take() {
            Some(dialog) => dialog,
            None => return,
        };
        match action {
            SettingsAction::Ok => {
                let ai_model_changed = dialog.original().ai_model != dialog.draft().ai_model;
                self.config.view = dialog.draft().clone();
                if !self.config.view.restore_tabs {
                    self.config.tabs = TabsConfig::default();
                }
                self.apply_view(ctx, dialog.draft());
                self.save_config(true);
                if ai_model_changed && matches!(self.ai_status.state, AiState::Loading { .. } | AiState::Loaded { .. }) {
                    self.send(Command::LoadAi { model: self.config.view.ai_model, download: false }, Pending::AiControl);
                }
                if let Some(options) = dialog.changed_comparison() {
                    self.send(Command::SetComparisonOptions(options.clone()), Pending::ComparisonOptions);
                }
            }
            SettingsAction::Cancel | SettingsAction::OpenConfigFile => self.apply_view(ctx, dialog.original()),
        }
    }

    /// Writes the file first if it doesn't exist yet, so the editor has something to open.
    fn open_config_file(&mut self) {
        let path = match self.config_path.clone() {
            Some(path) => path,
            None => {
                self.report_error("Cannot open the settings file: no config directory".to_string());
                return;
            }
        };
        if !path.exists() || self.config_migrated {
            if !self.config.view.restore_tabs {
                self.config.tabs = TabsConfig::default();
            }
            self.save_config(false);
        }
        if let Err(error) = config::open_command(&path).spawn() {
            self.report_error(format!("Cannot open {}: {error}", path.display()));
        }
    }

    /// `from_settings` is an explicit save by the user: a config file that failed to load is then backed up and replaced.
    fn save_config(&mut self, from_settings: bool) {
        let path = match self.config_path.as_deref() {
            Some(path) => path,
            None => return,
        };
        if !self.config_writable && !from_settings {
            return;
        }
        let backed_up = if self.config_writable { Ok(()) } else { config::back_up_broken(path) };
        self.config_writable = backed_up.is_ok();
        match backed_up.and_then(|()| config::save(path, &self.config)) {
            Ok(()) => self.config_migrated = false,
            Err(error) => {
                log::error!("{error}");
                self.messages.push(Instant::now(), WINDOW_TITLE, &error.to_string(), true);
            }
        }
    }

    /// Sends a command and remembers what it was for. Returns `None` if the engine is gone.
    fn send(&mut self, command: Command, kind: Pending) -> Option<RequestId> {
        let tracked_job = command_job_kind(&command);
        match self.tab.client.send(command) {
            Ok(id) => {
                self.tab.pending.insert(id.clone(), kind);
                if let Some(job_kind) = tracked_job {
                    self.tab.job_started.insert(id.clone(), (job_kind, Instant::now()));
                }
                Some(id)
            }
            Err(error) => {
                self.report_error(format!("Cannot reach the engine: {error}"));
                None
            }
        }
    }

    fn cancel_active_job(&mut self) {
        if self.tab.canceling_job || self.tab.engine_stopped {
            return;
        }
        if self.tab.active_job.is_none() && self.tab.job_started.is_empty() {
            return;
        }
        self.tab.canceling_job = true;
        self.send(Command::Cancel, Pending::Cancel);
    }

    fn visible_job(&self) -> Option<JobProgress> {
        if let Some(progress) = &self.tab.active_job
            && progress.cause.as_ref().is_none_or(|id| self.tab.pending.contains_key(id))
        {
            return Some(progress.clone());
        }
        self.tab
            .job_started
            .iter()
            .filter(|(id, (_, started))| self.tab.pending.contains_key(id) && started.elapsed() >= JOB_INDICATOR_DELAY)
            .min_by_key(|(id, _)| *id)
            .map(|(id, (job, _))| JobProgress {
                cause: Some(id.clone()),
                job: job.clone(),
                done: 0,
                total: 0,
            })
    }

    /// Adds a message of the active tab to the Messages window.
    fn log_message(&mut self, text: &str, is_error: bool) {
        let tab = self.tab.title();
        self.messages.push(Instant::now(), &tab, text, is_error);
    }

    /// Shows the outcome of something the user did in the status bar.
    fn report_info(&mut self, text: &str) {
        self.log_message(text, false);
        self.tab.status = Some(Status { text: text.to_string(), is_error: false });
    }

    fn report_error(&mut self, text: String) {
        log::error!("{text}");
        self.log_message(&text, true);
        if self.tab.mirror.is_some() {
            self.tab.status = Some(Status { text, is_error: true });
        } else {
            self.tab.error = Some(text);
        }
    }

    fn is_opening(&self) -> bool {
        self.tab.pending.values().any(|kind| *kind == Pending::Open)
    }

    fn request_resync(&mut self) {
        if let Some(mirror) = self.tab.mirror.as_mut() {
            mirror.resync_requested();
        }
        self.send(Command::Resync, Pending::Resync);
    }

    fn drain_messages(&mut self, ctx: &egui::Context, foreground: bool) {
        if foreground {
            for response in std::mem::take(&mut self.tab.deferred_responses) {
                self.handle_response(ctx, response.id, response.result);
            }
        }
        while !self.tab.engine_stopped {
            match self.tab.client.try_recv() {
                Ok(Some(HostMessage::Response(response)))
                    if !foreground && response.result.as_ref().is_err_and(|error| error.kind == ErrorKind::NeedsConfirmation) =>
                {
                    self.tab.deferred_responses.push(response);
                }
                Ok(Some(message)) => self.handle_message(ctx, message),
                Ok(None) => break,
                Err(error) => {
                    self.tab.engine_stopped = true;
                    self.tab.pending.clear();
                    self.tab.active_job = None;
                    self.tab.job_started.clear();
                    self.tab.canceling_job = false;
                    self.report_error(format!("The engine stopped: {error}"));
                }
            }
        }
    }

    fn handle_message(&mut self, ctx: &egui::Context, message: HostMessage) {
        if !matches!(message, HostMessage::Event(Event::Progress(_) | Event::CharDiffs(_) | Event::AiStatus(_))) {
            self.tab.panes.find.stale = true;
        }
        match message {
            HostMessage::Event(Event::Snapshot(snapshot)) => {
                let opening = self.is_opening();
                let initial_region = snapshot.current_region.clone();
                if opening {
                    self.tab.indentation_override = None;
                    self.tab.panes = PaneState {
                        merge_fraction: self.tab.panes.merge_fraction.clone(),
                        ..PaneState::default()
                    };
                    self.tab.status = None;
                }
                if let Some(dialog) = self.tab.heuristics.as_mut() {
                    dialog.forget_proposal();
                }
                let mut mirror = Mirror::from_snapshot(snapshot, self.view().align_output);
                if let Some(previous) = self.tab.mirror.as_ref() {
                    mirror.keep_analysis_from(previous);
                }
                self.tab.language.follow(&mirror);
                self.tab.mirror = Some(mirror);
                self.tab.detected_indentation.set(None);
                self.tab.folds.language = None;
                self.tab.syntax.language = None;
                self.tab.scopes.language = None;
                self.tab.panes.void_row = None;
                if opening && let Some(region) = initial_region {
                    self.jump_to(region);
                }
                self.tab.error = None;
                self.enlarge_window(ctx);
            }
            HostMessage::Event(Event::Delta(delta)) => {
                let from_undo = delta.cause.as_ref().is_some_and(|cause| self.tab.pending.get(cause) == Some(&Pending::UndoRedo));
                let chosen_region = match (delta.cause.as_ref().and_then(|cause| self.tab.pending.get(cause)), &delta.change) {
                    (Some(Pending::Choose(region)), _) => region.clone(),
                    (Some(Pending::AiResolve(Some(_))), Change::OutputEdited { merge, .. }) => Some(merge.at),
                    _ => None,
                };
                let changed_end = match &delta.change {
                    Change::OutputEdited { range, text, .. } if from_undo => Some(range.start + text.len()),
                    _ => None,
                };
                let asked = match &delta.change {
                    Change::AlignmentsChanged(alignments) => alignments.ask,
                    _ => None,
                };
                let edits_output = matches!(delta.change, Change::OutputEdited { .. });
                let outcome = match self.tab.mirror.as_mut() {
                    Some(mirror) => mirror.apply_delta(delta),
                    None => DeltaOutcome::Ignored,
                };
                match outcome {
                    DeltaOutcome::NeedsResync => {
                        log::warn!("the session view fell out of step with the engine; resyncing");
                        self.request_resync();
                    }
                    DeltaOutcome::Applied => {
                        self.tab.folds.output_stale |= edits_output;
                        self.tab.syntax.output_stale |= edits_output;
                        self.tab.scopes.output_stale |= edits_output;
                        if edits_output {
                            self.tab.detected_indentation.set(None);
                        }
                        if let Some(offset) = changed_end
                            && let Some(lines) = self.tab.mirror.as_ref().and_then(|mirror| lines_of(mirror, Document::D))
                        {
                            self.tab.panes.set_caret(Document::D, Cursor::at(editing::position_of(lines, offset)), None);
                            self.tab.panes.reveal_caret = true;
                        } else if let Some(region) = chosen_region {
                            self.focus_output_region(region);
                        } else if edits_output
                            && let Some((Document::D, cursor)) = self.tab.panes.caret
                            && let Some(mirror) = self.tab.mirror.as_ref()
                        {
                            if let Some(lines) = lines_of(mirror, Document::D) {
                                let clamped = Cursor {
                                    anchor: editing::clamp(lines, cursor.anchor),
                                    head: editing::clamp(lines, cursor.head),
                                };
                                self.tab.panes.caret = Some((Document::D, clamped));
                            }
                            if let Some(row) = self.tab.panes.void_row
                                && rows_of(mirror, Document::D).and_then(|rows| rows.row(row)).is_none_or(|pane_row| pane_row.line.is_some())
                            {
                                self.tab.panes.void_row = None;
                            }
                        }
                        if let Some(number) = asked {
                            self.tab.inset_prompt = self.tab.mirror.as_ref().and_then(|mirror| mirror.alignments().insets.iter().find(|choice| choice.number == number).cloned());
                        }
                    }
                    DeltaOutcome::Ignored => {}
                }
            }
            HostMessage::Event(Event::CurrentRegion(current)) => {
                let applied = self.tab.mirror.as_mut().is_some_and(|mirror| mirror.apply_current_region(&current));
                let selected = current.cause.as_ref().is_some_and(|cause| self.tab.pending.get(cause) == Some(&Pending::SelectRegion));
                if !selected
                    && let Some(cause) = current.cause.as_ref()
                    && let Some(kind) = self.tab.pending.get_mut(cause)
                {
                    *kind = Pending::Navigated;
                }
                if applied && let Some(region) = current.region {
                    if selected {
                        self.tab.panes.jump = Some(region);
                    } else {
                        self.jump_to(region);
                    }
                }
            }
            HostMessage::Event(Event::HeuristicProposal(proposal)) => {
                let asked = proposal.cause.as_ref().is_some_and(|cause| self.tab.pending.get(cause) == Some(&Pending::HeuristicPropose));
                if asked && let Some(dialog) = self.tab.heuristics.as_mut() {
                    dialog.set_proposal(proposal);
                }
            }
            HostMessage::Event(Event::AiStatus(status)) => {
                let previous_error = self.ai_status.error.clone();
                let new_error = status.error.clone();
                self.ai_status = status;
                if let Some(error) = new_error
                    && previous_error.as_deref() != Some(error.as_str())
                {
                    self.report_error(format!("Local AI: {error}"));
                }
            }
            HostMessage::Event(Event::FoldRanges(found)) => {
                self.tab.folds.answered(found.cause.as_ref());
                if let Some(mirror) = self.tab.mirror.as_mut() {
                    self.tab.folds.output_stale |= mirror.set_fold_ranges(found);
                }
            }
            HostMessage::Event(Event::SyntaxHighlights(found)) => {
                self.tab.syntax.answered(found.cause.as_ref());
                if let Some(mirror) = self.tab.mirror.as_mut() {
                    self.tab.syntax.output_stale |= mirror.set_syntax_highlights(found);
                }
            }
            HostMessage::Event(Event::Scopes(found)) => {
                self.tab.scopes.answered(found.cause.as_ref());
                if let Some(mirror) = self.tab.mirror.as_mut() {
                    self.tab.scopes.output_stale |= mirror.set_scopes(found);
                }
            }
            HostMessage::Event(Event::Progress(progress)) => {
                if progress.cause.as_ref().is_none_or(|id| self.tab.pending.contains_key(id)) {
                    self.tab.active_job = Some(progress);
                }
            }
            HostMessage::Event(Event::CharDiffs(update)) => {
                if let Some(mirror) = self.tab.mirror.as_mut() {
                    mirror.apply_char_diffs(update);
                }
            }
            HostMessage::Response(Response { id, result }) => self.handle_response(ctx, id, result),
        }
    }


    fn request_document_analysis(&mut self) {
        self.request_syntax_highlights();
        self.request_fold_ranges();
        self.request_scopes();
    }


    fn request_fold_ranges(&mut self) {
        self.request_analysis(|tab| &mut tab.folds, |language, documents| Command::FindFoldRanges { language, documents }, Pending::FoldRanges);
    }


    fn request_syntax_highlights(&mut self) {
        if self.view().syntax_highlighting {
            self.request_analysis(|tab| &mut tab.syntax, |language, documents| Command::FindSyntaxHighlights { language, documents }, Pending::SyntaxHighlights);
        }
    }


    fn request_scopes(&mut self) {
        if self.view().show_sticky_headers {
            self.request_analysis(|tab| &mut tab.scopes, |language, documents| Command::FindScopes { language, documents }, Pending::Scopes);
        }
    }


    /// Asks for one kind of analysis of the documents that need it.
    fn request_analysis(&mut self, analysis: fn(&mut DocumentTab) -> &mut DocumentAnalysis, command: fn(String, Vec<Document>) -> Command, kind: Pending) {
        if self.tab.mirror.is_none() || self.tab.engine_stopped {
            return;
        }
        let language = self.tab.language.current().name().to_string();
        let Some(documents) = analysis(&mut self.tab).take_documents(&language) else { return };
        let request = self.send(command(language, documents), kind);
        analysis(&mut self.tab).request = request;
    }


    /// The pane folding acts on: the one with the caret, or else the scroll leader.
    fn fold_pane(&self) -> Document {
        match self.tab.panes.caret {
            Some((document, _)) => document,
            None => self.tab.panes.scroll_leader(self.tab.mirror.as_ref().is_some_and(|mirror| mirror.is_aligned())),
        }
    }


    /// Folds the innermost range around the caret that is not folded yet, and puts the caret at the end of its header line, before the Fold Ellipsis.
    fn fold_at_caret(&mut self) {
        let document = self.fold_pane();
        let Some(mirror) = self.tab.mirror.as_mut() else { return };
        let line = self.tab.panes.caret_in(document.clone()).map_or(0, |cursor| cursor.head.line);
        let Some(range) = mirror.folds(document.clone()).innermost_unfolded(line) else {
            return;
        };
        if mirror.change_folds(document.clone(), |folds| folds.fold(range.clone())) && self.tab.panes.caret_in(document.clone()).is_some() {
            self.caret_to_line_end(document, range.start);
        }
    }


    /// Unfolds the fold whose header has the caret, or else the innermost fold around it.
    fn unfold_at_caret(&mut self) {
        let document = self.fold_pane();
        let line = self.tab.panes.caret_in(document.clone()).map_or(0, |cursor| cursor.head.line);
        if let Some(mirror) = self.tab.mirror.as_mut() {
            mirror.change_folds(document, |folds| folds.unfold_at(line));
        }
    }


    fn fold_all(&mut self, fold: bool) {
        let document = self.fold_pane();
        if let Some(mirror) = self.tab.mirror.as_mut() {
            mirror.change_folds(document.clone(), |folds| if fold { folds.fold_all() } else { folds.unfold_all() });
        }
        self.park_caret_out_of_folds(document);
    }


    /// Folds or unfolds the range whose header is `line`, as its button in the fold column does.
    fn toggle_fold(&mut self, document: Document, line: usize) {
        let Some(mirror) = self.tab.mirror.as_mut() else { return };
        let folds = mirror.folds(document.clone());
        if folds.is_folded(line) {
            mirror.change_folds(document, |folds| folds.unfold_at(line));
            return;
        }
        if let Some(range) = folds.range_at(line) {
            mirror.change_folds(document.clone(), |folds| folds.fold(range));
            self.park_caret_out_of_folds(document);
        }
    }


    /// A fold that now hides the caret in `document` would unfold again at once, so the caret goes to the end of the header of the outermost fold that hides it.
    fn park_caret_out_of_folds(&mut self, document: Document) {
        let Some(cursor) = self.tab.panes.caret_in(document.clone()) else { return };
        let header = self.tab.mirror.as_ref().and_then(|mirror| mirror.folds(document.clone()).outermost_hiding(cursor.head.line));
        if let Some(header) = header {
            self.caret_to_line_end(document, header);
        }
    }


    fn caret_to_line_end(&mut self, document: Document, line: usize) {
        let Some(lines) = self.tab.mirror.as_ref().and_then(|mirror| lines_of(mirror, document.clone())) else { return };
        let position = editing::Position {
            line: line.clone(),
            column: lines.line_chars(line),
        };
        self.tab.panes.set_caret(document, Cursor::at(position), None);
        self.tab.panes.reveal_caret = true;
    }


    /// The caret entered a fold, by keys, a find or a jump: the folds that hide it unfold. On the closing token shown after a Fold Ellipsis it stays folded.
    fn unfold_around_caret(&mut self) {
        let Some((document, cursor)) = self.tab.panes.caret else { return };
        let Some(mirror) = self.tab.mirror.as_mut() else { return };
        let line = cursor.head.line;
        let text = lines_of(mirror, document.clone()).map_or("", |lines| lines.line(line));
        if folding::on_shown_closing(mirror.folds(document.clone()), line, text, cursor.head.column) {
            return;
        }
        if mirror.change_folds(document, |folds| folds.reveal(line..line)) {
            self.tab.panes.void_row = None;
        }
    }

    /// Scrolls every pane to `region`, with context rows above it, unless every pane already shows all of it, and puts the caret, hidden, at its start in the pane that has it (A when none does).
    fn jump_to(&mut self, region: usize) {
        if let Some(mirror) = self.tab.mirror.as_mut() {
            mirror.reveal_region(region);
        }
        self.tab.panes.jump = Some(region);
        let document = self.tab.panes.caret.map_or(Document::A, |(document, _)| document);
        self.caret_to_region(document, region, true);
    }

    /// Puts the caret at the start of `region` in `document`; `hidden` keeps it from being drawn until it moves again.
    fn caret_to_region(&mut self, document: Document, region: usize, hidden: bool) {
        let target = self.tab.mirror.as_ref().and_then(|mirror| region_start_caret(mirror, document.clone(), region));
        if let Some((cursor, void_row)) = target {
            if hidden {
                self.tab.panes.set_hidden_caret(document, cursor, void_row);
            } else {
                self.tab.panes.set_caret(document, cursor, void_row);
            }
        }
    }

    /// Gives the output pane the keyboard and shows the start of the chosen region.
    fn focus_output_region(&mut self, region: usize) {
        let Some(mirror) = self.tab.mirror.as_mut() else { return };
        if let Some(line) = mirror.unfolded_rows(Document::D).map(Rows::Mapped).and_then(|rows| rows.line_at_or_after(rows.region_start(region)?)) {
            mirror.change_folds(Document::D, |folds| folds.reveal(line..line));
        }
        self.caret_to_region(Document::D, region, false);
        self.tab.panes.strip_focused = false;
        self.tab.panes.reveal_caret = true;
    }

    fn handle_response(&mut self, ctx: &egui::Context, id: RequestId, result: Result<(), kdiff4_protocol::ProtocolError>) {
        let kind = match self.tab.pending.remove(&id) {
            Some(kind) => kind,
            None => return,
        };
        let finished_tracked_job = self.tab.job_started.remove(&id).is_some();
        let finished_active_job = self.tab.active_job.as_ref().is_some_and(|job| job.cause.as_ref() == Some(&id));
        if finished_active_job || (finished_tracked_job && self.tab.job_started.is_empty()) {
            self.tab.active_job = None;
            self.tab.canceling_job = false;
        }
        let error = match result {
            Ok(()) => {
                if kind == Pending::Save && self.view().success_blink.enabled {
                    self.success_blink_started_at = Some(ctx.input(|input| input.time));
                    ctx.request_repaint();
                }
                let mut kept = false;
                self.tab.status = match kind {
                    Pending::Save => self.tab.mirror.as_ref().and_then(Mirror::output).and_then(|output| output.path.clone()).map(|path| {
                        log::info!("saved {}", path.display());
                        self.tab.saved_output = Some(path.clone());
                        Status {
                            text: format!("Saved {}", path.display()),
                            is_error: false,
                        }
                    }),
                    Pending::Edit | Pending::Resync | Pending::UndoRedo | Pending::Navigated | Pending::SelectRegion | Pending::SetOutputEol | Pending::HeuristicPropose | Pending::FoldRanges | Pending::SyntaxHighlights | Pending::Scopes | Pending::Cancel | Pending::AiControl => {
                        kept = true;
                        self.tab.status.take()
                    }
                    Pending::AiResolve(_) => self.tab.mirror.as_ref().map(|mirror| Status {
                        text: format!("AI resolved. {}", mirror.difference_summary()),
                        is_error: false,
                    }),
                    Pending::Navigate(to) => Some(Status {
                        text: format!("No {}", navigation_noun(to)),
                        is_error: false,
                    }),
                    Pending::Open | Pending::LoadSource(_) | Pending::Choose(_) | Pending::ChooseEverywhere(..) | Pending::ComparisonOptions => self.tab.mirror.as_ref().map(|mirror| Status {
                        text: mirror.difference_summary(),
                        is_error: false,
                    }),
                    Pending::SetOutputPath => None,
                    Pending::ReplaceAll(count) => Some(Status {
                        text: replaced_summary(count),
                        is_error: false,
                    }),
                    Pending::AlignmentEdit => self.tab.mirror.as_ref().filter(|mirror| mirror.alignments().changed).map(|_| Status {
                        text: ALIGNMENTS_CHANGED_HINT.to_string(),
                        is_error: false,
                    }),
                    Pending::Reload => self.tab.mirror.as_ref().map(|mirror| Status {
                        text: format!("Reloaded. {}", mirror.difference_summary()),
                        is_error: false,
                    }),
                    Pending::ApplyAlignments => self.tab.mirror.as_ref().map(|mirror| Status {
                        text: format!("Alignments applied. {}", mirror.difference_summary()),
                        is_error: false,
                    }),
                    Pending::HeuristicApply(_, _, auto_resolve_ai) => {
                        if auto_resolve_ai {
                            self.resolve_all_conflicts_with_ai();
                        }
                        self.tab.mirror.as_ref().map(|mirror| Status {
                            text: format!("Alignments applied. {}", mirror.difference_summary()),
                            is_error: false,
                        })
                    }
                };
                if !kept && let Some(status) = self.tab.status.clone() {
                    self.log_message(&status.text, status.is_error);
                }
                return;
            }
            Err(error) => error,
        };
        if error.kind == ErrorKind::Canceled {
            match kind {
                Pending::Open => {
                    self.tab.error = None;
                    self.report_info("Canceled");
                }
                Pending::FoldRanges => {
                    self.tab.folds.request = None;
                    log::debug!("fold ranges canceled");
                }
                Pending::SyntaxHighlights => {
                    self.tab.syntax.request = None;
                    log::debug!("syntax highlights canceled");
                }
                Pending::Scopes => {
                    self.tab.scopes.request = None;
                    log::debug!("scopes canceled");
                }
                Pending::HeuristicPropose => match self.tab.heuristics.as_mut() {
                    Some(dialog) => dialog.set_error("Canceled".to_string()),
                    None => self.report_info("Canceled"),
                },
                Pending::Cancel => {}
                _ => self.report_info("Canceled"),
            }
            return;
        }
        match kind {
            Pending::Cancel => log::warn!("cannot cancel job: {}", error.message),
            Pending::Open => {
                log::error!("{}", error.message);
                self.log_message(&error.message, true);
                self.tab.error = Some(error.message);
            }
            Pending::FoldRanges => {
                self.tab.folds.request = None;
                log::warn!("cannot find the fold ranges: {}", error.message);
            }
            Pending::SyntaxHighlights => {
                self.tab.syntax.request = None;
                log::warn!("cannot find syntax highlights: {}", error.message);
            }
            Pending::Scopes => {
                self.tab.scopes.request = None;
                log::warn!("cannot find sticky header scopes: {}", error.message);
            }
            Pending::Edit => {
                let rejected = self.tab.mirror.as_ref().is_some_and(|mirror| mirror.edit_rejected(&id));
                self.report_error(format!("The engine rejected an edit: {}", error.message));
                if rejected {
                    self.request_resync();
                }
            }
            Pending::LoadSource(document) => self.report_error(format!("Cannot load {}: {}", document.letter(), error.message)),
            Pending::Reload if error.kind == ErrorKind::NeedsConfirmation => {
                if open_dialog::confirm_reload() {
                    self.send(Command::Reload { confirmed: true }, Pending::Reload);
                }
            }
            Pending::Reload => self.report_error(format!("Cannot reload: {}", error.message)),
            Pending::SetOutputPath => self.report_error(format!("Cannot change the output path: {}", error.message)),
            Pending::SetOutputEol => self.report_error(format!("Cannot change the line ending style: {}", error.message)),
            Pending::Save => self.report_error(format!("Cannot save: {}", error.message)),
            Pending::ChooseEverywhere(base, document) if error.kind == ErrorKind::NeedsConfirmation => {
                if open_dialog::confirm_choose_everywhere(document) {
                    self.send(Command::ChooseEverywhere { base, document, confirmed: true }, Pending::ChooseEverywhere(base, document));
                }
            }
            Pending::Choose(_) | Pending::ChooseEverywhere(..) => self.report_error(format!("Cannot choose: {}", error.message)),
            Pending::Resync => self.report_error(format!("Cannot resync with the engine: {}", error.message)),
            Pending::UndoRedo => self.report_error(format!("Cannot undo or redo: {}", error.message)),
            Pending::ReplaceAll(_) => self.report_error(format!("Cannot replace: {}", error.message)),
            Pending::Navigate(_) | Pending::Navigated => self.report_error(format!("Cannot navigate: {}", error.message)),
            Pending::SelectRegion => self.report_error(format!("Cannot select the region: {}", error.message)),
            Pending::ComparisonOptions => self.report_error(format!("Cannot apply the comparison options: {}", error.message)),
            Pending::AlignmentEdit => self.report_error(format!("Cannot change the alignments: {}", error.message)),
            Pending::ApplyAlignments if error.kind == ErrorKind::NeedsConfirmation => {
                if open_dialog::confirm_apply_alignments() {
                    self.send(Command::ApplyAlignments { confirmed: true }, Pending::ApplyAlignments);
                }
            }
            Pending::ApplyAlignments => self.report_error(format!("Cannot apply the alignments: {}", error.message)),
            Pending::HeuristicPropose if error.kind == ErrorKind::NeedsConfirmation && self.tab.heuristics.is_some() => {
                if open_dialog::confirm_ai_download(&error.message) {
                    self.download_ai();
                    self.find_heuristic_matches();
                } else if let Some(dialog) = self.tab.heuristics.as_mut() {
                    dialog.set_error(HEURISTICS_WITHOUT_AI_HINT.to_string());
                }
            }
            Pending::HeuristicPropose => match self.tab.heuristics.as_mut() {
                Some(dialog) => dialog.set_error(error.message),
                None => self.report_error(format!("Cannot find heuristic alignments: {}", error.message)),
            },
            Pending::HeuristicApply(alignments, within, auto_resolve_ai) if error.kind == ErrorKind::NeedsConfirmation => {
                if open_dialog::confirm_apply_alignments() {
                    self.send(Command::ApplyHeuristicAlignments { alignments: alignments.clone(), confirmed: true, within }, Pending::HeuristicApply(alignments, within, auto_resolve_ai));
                }
            }
            Pending::HeuristicApply(..) => self.report_error(format!("Cannot apply the heuristic alignments: {}", error.message)),
            Pending::AiResolve(region) if error.kind == ErrorKind::NeedsConfirmation => {
                if open_dialog::confirm_ai_download(&error.message) {
                    self.download_ai_and_resolve(region);
                }
            }
            Pending::AiControl if error.kind == ErrorKind::NeedsConfirmation => {
                if open_dialog::confirm_ai_download(&error.message) {
                    self.download_ai();
                }
            }
            Pending::AiResolve(_) => self.report_error(format!("AI resolution failed: {}", error.message)),
            Pending::AiControl => self.report_error(format!("Local AI error: {}", error.message)),
        }
    }

    fn handle_form_action(&mut self, action: FormAction) {
        match action {
            FormAction::Browse(document) => {
                if let Some(path) = self.pick_open_path(document) {
                    self.tab.form.set_path(document, &path);
                }
            }
            FormAction::Run => {
                if let Some(files) = self.tab.form.confirmed_files() {
                    self.open_files(files);
                    self.place_tab_beside_related(self.tab.id);
                }
            }
            FormAction::Cancel => {}
        }
    }

    fn open_form(&mut self) {
        if self.open_dialog.is_none() && !self.tab_switch_blocked() {
            self.open_dialog = Some(OpenForm::default());
            self.open_dialog_wait_since = None;
        }
    }


    fn open_in_tab(&mut self, ctx: &egui::Context, files: OpenFiles) -> bool {
        if !self.tab.is_blank() && !self.activate_new_tab(ctx) {
            return false;
        }
        self.tab.required_output = files.output.clone();
        self.tab.form.set_files(&files);
        let dispatched = self.open_files(files);
        self.place_tab_beside_related(self.tab.id);
        self.reveal_tab = true;
        dispatched
    }


    /// Waits briefly for a freshly launched or restored main window to finish maximizing or positioning so the native Open dialog centers over its final rectangle.
    fn open_dialog_window_ready(&mut self, ctx: &egui::Context) -> bool {
        let Some(since) = self.open_dialog_wait_since else {
            return true;
        };
        if ctx.embed_viewports() {
            self.open_dialog_wait_since = None;
            self.expect_maximized = false;
            return true;
        }
        let viewport = ctx.input(|input| input.viewport().clone());
        let timed_out = since.elapsed() >= OPEN_DIALOG_SETTLE_TIMEOUT;
        let ready = !self.restore_window_state
            && !self.activate_window
            && viewport.minimized != Some(true)
            && viewport.outer_rect.is_some()
            && (!self.expect_maximized || viewport.maximized == Some(true));
        if ready || timed_out {
            self.open_dialog_wait_since = None;
            self.expect_maximized = false;
            return true;
        }
        false
    }


    fn show_open_dialog(&mut self, ctx: &egui::Context) {
        if self.pending_open_dialog && !self.tab_switch_blocked() {
            self.pending_open_dialog = false;
            self.open_dialog = Some(OpenForm::default());
            self.open_dialog_wait_since = Some(Instant::now());
        }
        if self.open_dialog.is_none() || self.updater.update_window.is_some() || self.close_confirmation.is_some() {
            return;
        }
        if !self.open_dialog_window_ready(ctx) {
            ctx.request_repaint_after(std::time::Duration::from_millis(16));
            return;
        }
        let Some(form) = self.open_dialog.as_mut() else { return };
        let mut action = None;
        let spec = DialogSpec { id: "open_dialog", title: "Open", width: open_dialog::DIALOG_WIDTH, closable: true, resizable: None };
        let closed = self.dialogs.show(ctx, &spec, |ui| {
            action = form.show(ui, None, None, true);
        });
        if action.is_none() && closed {
            action = Some(FormAction::Cancel);
        }
        match action {
            Some(FormAction::Browse(document)) => {
                if let Some(path) = self.pick_open_path(document.clone())
                    && let Some(form) = self.open_dialog.as_mut()
                {
                    form.set_path(document, &path);
                }
            }
            Some(FormAction::Run) => {
                let confirmed = self.open_dialog.as_ref().and_then(OpenForm::confirmed_files);
                if let Some(files) = confirmed {
                    self.open_dialog = None;
                    self.open_dialog_wait_since = None;
                    self.open_in_tab(ctx, files);
                    ctx.request_repaint();
                }
            }
            Some(FormAction::Cancel) => {
                self.open_dialog = None;
                self.open_dialog_wait_since = None;
                ctx.request_repaint();
            }
            None => {}
        }
    }

    fn pick_open_path(&mut self, document: Document) -> Option<PathBuf> {
        let path = open_dialog::pick_file(document, self.config.recent.last_dir.as_deref())?;
        self.remember_dir(&path);
        Some(path)
    }

    fn open_files(&mut self, files: OpenFiles) -> bool {
        self.tab.error = None;
        if let Some(preopened) = self.preopened.take() {
            if self.tab.id == 0 && preopened.files == files {
                self.tab.pending.insert(preopened.id.clone(), Pending::Open);
                self.tab.job_started.insert(preopened.id, (JobKind::Open, preopened.started_at));
                return true;
            }
            self.cancel_unused_preopened(preopened);
        }
        self.send(Command::Open(files), Pending::Open).is_some()
    }

    fn remember_dir(&mut self, picked: &Path) {
        self.set_last_dir(open_dialog::remembered_dir(picked));
    }

    fn set_last_dir(&mut self, dir: Option<PathBuf>) {
        if dir.is_none() || dir == self.config.recent.last_dir {
            return;
        }
        self.config.recent.last_dir = dir;
        self.save_config(false);
    }

    /// The pane the find bar searches: the one with the caret, else the first document.
    fn find_target(&self) -> Option<Document> {
        self.tab.panes
            .caret
            .map(|(document, _)| document)
            .or_else(|| self.tab.mirror.as_ref().and_then(|mirror| mirror.documents().first()).map(|text| text.document))
    }

    /// Shows the find bar with the keyboard, searching for the selected text if it is on one line.
    fn open_find(&mut self) {
        self.dismiss_conflict_wrap();
        let selected = self.tab.panes.caret.and_then(|(document, cursor)| {
            let (start, end) = cursor.range();
            let lines = lines_of(self.tab.mirror.as_ref()?, document)?;
            let text: String = lines.line(start.line).chars().skip(start.column).take(end.column.saturating_sub(start.column)).collect();
            (start.line == end.line && !text.is_empty()).then_some(text)
        });
        if let Some(text) = selected {
            self.tab.panes.find.query = text;
        }
        self.tab.panes.find.open = true;
        self.tab.panes.find.focus = true;
        self.tab.panes.find.replace_open = false;
    }

    /// Shows the find bar with its replace row, which searches D.
    fn open_replace(&mut self) {
        if !self.is_merge() {
            return;
        }
        self.open_find();
        self.tab.panes.find.replace_open = true;
    }

    /// The pane the find bar searches: D while its replace row is shown, else the pane with the caret.
    fn search_target(&self) -> Option<Document> {
        if self.tab.panes.find.replace_open && self.is_merge() {
            return Some(Document::D);
        }
        self.find_target()
    }

    /// Shows the Go to Line bar with the keyboard and an empty field.
    fn open_go_to_line(&mut self) {
        let bar = &mut self.tab.panes.go_to_line;
        bar.open = true;
        bar.focus = true;
        bar.text.clear();
    }

    /// The lines of the pane Go to Line acts on: the one with the caret, or the first.
    fn go_to_line_count(&self) -> usize {
        let mirror = self.tab.mirror.as_ref();
        self.find_target()
            .and_then(|document| lines_of(mirror?, document))
            .map_or(0, |lines| lines.count())
    }

    fn handle_go_to_line_event(&mut self, ctx: &egui::Context, event: GoToLineEvent) {
        self.dismiss_conflict_wrap();
        self.tab.panes.go_to_line.open = false;
        let GoToLineEvent::Go(position) = event else { return };
        let Some(document) = self.find_target() else { return };
        let lines = self.tab.mirror.as_ref().and_then(|mirror| lines_of(mirror, document.clone()));
        let Some(lines) = lines else { return };
        let cursor = Cursor::at(editing::clamp(lines, position));
        self.tab.panes.set_caret(document, cursor, None);
        self.tab.panes.strip_focused = false;
        self.tab.panes.reveal_caret = true;
        ctx.request_repaint();
    }

    /// Finds the matches in the searched panes again if needed, and follows the selection.
    fn refresh_find(&mut self) {
        if !self.tab.panes.find.open {
            return;
        }
        let Some(document) = self.search_target() else { return };
        let Some(mirror) = self.tab.mirror.as_ref() else { return };
        let all_panes = self.tab.panes.find.searches_all_panes();
        let panes: Vec<(Document, Lines<'_>)> = mirror
            .documents()
            .iter()
            .map(|text| text.document)
            .chain(mirror.is_merge().then_some(Document::D))
            .filter(|pane| all_panes || *pane == document)
            .filter_map(|pane| lines_of(mirror, pane).map(|lines| (pane, lines)))
            .collect();
        self.tab.panes.find.refresh(document, &panes);
        let selection = self.tab.panes.caret_in(document);
        self.tab.panes.find.follow(selection);
    }

    /// Selects a match, which makes its pane the searched one.
    fn select_match(&mut self, ctx: &egui::Context, document: Document, found: find::Match) {
        self.dismiss_conflict_wrap();
        self.tab.panes.set_caret(document, found.cursor(), None);
        self.tab.panes.strip_focused = false;
        self.tab.panes.reveal_caret = true;
        self.refresh_find();
        ctx.request_repaint();
    }

    /// Goes to the next or previous match from the caret of the searched pane, on into the other panes when all are searched. With nothing to search for, opens the find bar.
    fn find_step(&mut self, ctx: &egui::Context, forward: bool) {
        if self.tab.panes.find.query.is_empty() {
            self.open_find();
            return;
        }
        self.tab.panes.find.open = true;
        self.refresh_find();
        let Some(document) = self.tab.panes.find.document else { return };
        let cursor = self.tab.panes.caret_in(document).unwrap_or_default();
        if let Some((document, found)) = self.tab.panes.find.step(cursor, forward) {
            self.select_match(ctx, document, found);
        }
    }

    /// Replaces the match the selection of D covers with the replacement text, then goes to the next match. Without a selected match it only goes to the next one.
    fn replace_match(&mut self, ctx: &egui::Context) {
        self.refresh_find();
        let find = &self.tab.panes.find;
        let found = find.current.and_then(|index| find.matches.get(index)).filter(|_| find.document == Some(Document::D));
        let replaced = match (found, self.tab.mirror.as_ref().and_then(Mirror::output)) {
            (Some(found), Some(output)) => find::replace_one(output.lines(), found.clone(), &find.query, &find.replacement, find.options).ok().flatten(),
            _ => None,
        };
        match replaced {
            Some(text) if text.is_empty() => self.edit_output(EditKey::Delete),
            Some(text) => self.edit_output(EditKey::Insert(text)),
            None => {}
        }
        self.find_step(ctx, true);
    }

    /// Replaces every match in D with the replacement text, as one undo step of the engine.
    fn replace_all(&mut self) {
        let find = &self.tab.panes.find;
        let Some(mirror) = self.tab.mirror.as_ref() else { return };
        let (Some(base), Some(output)) = (mirror.navigation_base(), mirror.output()) else { return };
        let replacements = match find::replace_all(output.lines(), &find.query, &find.replacement, find.options) {
            Ok(replacements) => replacements,
            Err(_) => return,
        };
        if replacements.is_empty() {
            self.report_info(&replaced_summary(0));
            return;
        }
        let count = replacements.len();
        self.send(Command::ReplaceInOutput { base, replacements }, Pending::ReplaceAll(count));
    }

    fn handle_find_event(&mut self, ctx: &egui::Context, event: FindEvent) {
        match event {
            FindEvent::Changed => {
                self.refresh_find();
                let Some(document) = self.tab.panes.find.document else { return };
                let from = self.tab.panes.caret_in(document).map_or_else(Position::default, |cursor| cursor.range().0);
                if let Some((document, found)) = self.tab.panes.find.first(from) {
                    self.select_match(ctx, document, found);
                }
            }
            FindEvent::Next => self.find_step(ctx, true),
            FindEvent::Previous => self.find_step(ctx, false),
            FindEvent::Replace => self.replace_match(ctx),
            FindEvent::ReplaceAll => self.replace_all(),
            FindEvent::Close => {
                self.tab.panes.find.open = false;
                self.tab.panes.find.clear();
            }
        }
    }

    fn is_merge(&self) -> bool {
        self.tab.mirror.as_ref().is_some_and(Mirror::is_merge)
    }

    /// The sources disagree on the line ending style and nobody has chosen one for the output.
    fn eol_conflicts(&self) -> bool {
        self.tab.mirror.as_ref().and_then(Mirror::output).is_some_and(|output| output.eol == EolChoice::Conflict)
    }

    /// Without an output path, Save asks for one like Save As.
    fn save(&mut self) {
        let has_path = self.tab.mirror.as_ref().and_then(Mirror::output).is_some_and(|output| output.path.is_some());
        if !has_path {
            self.save_as();
        } else if self.eol_conflicts() {
            self.tab.eol_prompt = Some(PendingSave::Save);
        } else {
            self.send(Command::Save, Pending::Save);
        }
    }

    /// The native Save dialog asks before overwriting an existing file.
    fn save_as(&mut self) {
        if !self.is_merge() {
            return;
        }
        if let Some(path) = open_dialog::pick_file(Document::D, self.config.recent.last_dir.as_deref()) {
            self.remember_dir(&path);
            if self.eol_conflicts() {
                self.tab.eol_prompt = Some(PendingSave::SaveAs(path));
            } else {
                self.send(Command::SaveAs(path), Pending::Save);
            }
        }
    }

    fn handle_pane_action(&mut self, ctx: &egui::Context, action: PaneAction) {
        self.dismiss_conflict_wrap();
        match action {
            PaneAction::FocusStrip => self.tab.panes.strip_focused = true,
            PaneAction::Press {
                document,
                position,
                void_row,
                extend,
            } => {
                self.tab.panes.strip_focused = false;
                let cursor = match self.tab.panes.caret {
                    Some((current, cursor)) if extend && current == document => Cursor {
                        anchor: cursor.anchor,
                        head: position,
                    },
                    _ => Cursor::at(position),
                };
                self.tab.panes.set_caret(document, cursor, void_row);
                self.tab.panes.reveal_caret = false;
                surrender_focus(ctx);
            }
            PaneAction::SelectWord(document, position) => {
                self.tab.panes.strip_focused = false;
                if let Some(lines) = self.tab.mirror.as_ref().and_then(|mirror| lines_of(mirror, document.clone())) {
                    self.tab.panes.set_caret(document, editing::word_at(lines, position), None);
                }
            }
            PaneAction::SelectLineText(document, line) => {
                self.tab.panes.strip_focused = false;
                if let Some(lines) = self.tab.mirror.as_ref().and_then(|mirror| lines_of(mirror, document.clone())) {
                    self.tab.panes.set_caret(document, editing::line_text_at(lines, line), None);
                }
            }
            PaneAction::SelectLine(document, line) => {
                self.tab.panes.strip_focused = false;
                if let Some(lines) = self.tab.mirror.as_ref().and_then(|mirror| lines_of(mirror, document.clone())) {
                    self.tab.panes.set_caret(document, editing::line_at(lines, line), None);
                }
            }
            PaneAction::Drag { document, position, void_row } => {
                if let Some((current, cursor)) = self.tab.panes.caret
                    && current == document
                    && (cursor.head != position || self.tab.panes.void_row != void_row)
                {
                    self.tab.panes.set_caret(
                        document,
                        Cursor {
                            anchor: cursor.anchor,
                            head: position,
                        },
                        void_row,
                    );
                    self.tab.panes.reveal_caret = true;
                }
            }
            PaneAction::SelectRegion(document, region) => {
                self.tab.panes.strip_focused = false;
                self.caret_to_region(document, region, false);
                self.tab.panes.reveal_caret = false;
                surrender_focus(ctx);
                if let Some(base) = self.tab.mirror.as_ref().and_then(Mirror::navigation_base) {
                    self.send(Command::SetCurrentRegion { base, region: Some(region) }, Pending::SelectRegion);
                }
            }
            PaneAction::Copy => self.copy_selection(ctx),
            PaneAction::Cut => self.cut_selection(ctx),
            PaneAction::Paste => ctx.send_viewport_cmd(egui::ViewportCommand::RequestPaste),
            PaneAction::Undo => self.undo_redo(ctx, Command::Undo),
            PaneAction::Redo => self.undo_redo(ctx, Command::Redo),
            PaneAction::Choose(region, document) => self.choose_in(region, document),
            PaneAction::ResolveWithAi(region) => self.resolve_region_with_ai(region),
            PaneAction::ToggleFold(document, line) => self.toggle_fold(document, line),
            PaneAction::JumpToLine { document, line, top_rows } => {
                self.tab.panes.strip_focused = false;
                if let Some(mirror) = self.tab.mirror.as_mut() {
                    mirror.change_folds(document.clone(), |folds| folds.reveal(line..line));
                }
                self.tab.panes.set_caret(document.clone(), Cursor::at(Position { line: line.clone(), column: 0 }), None);
                self.tab.panes.reveal_caret = false;
                self.tab.panes.jump_line = Some((document, line, top_rows));
                surrender_focus(ctx);
            }
            PaneAction::MarkSelection(_) => self.mark_selected_lines(),
            PaneAction::MarkAnchor(document, position) => self.mark_anchor(document, position),
            PaneAction::RemoveAlignmentMark(document, number) => {
                self.send(Command::RemoveAlignmentMark { document, number }, Pending::AlignmentEdit);
            }
            PaneAction::SetAlignmentMarkLines(document, number, lines) => {
                self.send(Command::SetAlignmentMarkLines { document, number, lines }, Pending::AlignmentEdit);
            }
            PaneAction::RenumberAlignmentMark(document, number, to) => {
                self.send(Command::RenumberAlignmentMark { document, number, to }, Pending::AlignmentEdit);
            }
            PaneAction::PlaceAlignment(number, slot) => {
                self.send(Command::PlaceAlignment { number, slot }, Pending::AlignmentEdit);
            }
            PaneAction::CommitPath(document, text) => {
                let path = paths::clean_path_text(&text).map(PathBuf::from);
                self.change_path(document, path);
            }
            PaneAction::Browse(document) => {
                if let Some(path) = open_dialog::pick_file(document.clone(), self.config.recent.last_dir.as_deref()) {
                    self.remember_dir(&path);
                    self.change_path(document, Some(path));
                }
            }
            PaneAction::CopyPath(document) => self.copy_path(ctx, document, false),
            PaneAction::CopyFileName(document) => self.copy_path(ctx, document, true),
            PaneAction::Reveal(document) => self.reveal(document),
        }
    }

    fn path_of(&self, document: Document) -> Option<PathBuf> {
        let mirror = self.tab.mirror.as_ref()?;
        match document {
            Document::D => mirror.output().and_then(|output| output.path.clone()),
            source => mirror.document(source).map(|text| text.path.clone()),
        }
    }

    /// The document whose pane has the caret, if it has a path: what Copy Path and the like act on outside a header.
    fn caret_document_with_path(&self) -> Option<Document> {
        self.tab.panes.caret
            .as_ref()
            .map(|(document, _)| document.clone())
            .filter(|document| self.path_of(document.clone()).is_some())
    }

    fn copy_path(&self, ctx: &egui::Context, document: Document, name_only: bool) {
        let Some(path) = self.path_of(document) else { return };
        let text = match name_only {
            true => path.file_name().map(|name| name.to_string_lossy().into_owned()),
            false => Some(path.display().to_string()),
        };
        if let Some(text) = text {
            ctx.copy_text(text);
        }
    }

    fn reveal(&mut self, document: Document) {
        let Some(path) = self.path_of(document) else { return };
        if let Err(error) = paths::reveal_command(&path).spawn() {
            self.report_error(format!("Cannot show {} in the file manager: {error}", path.display()));
        }
    }

    /// The files of this tab with the sides exchanged: A and B, or B and C when three documents are compared. Labels move with their files.
    fn swapped_files(&self) -> Option<OpenFiles> {
        let mut files = self.tab.reopen_files()?;
        match files.c.as_mut() {
            Some(c) => {
                std::mem::swap(&mut files.b, c);
                std::mem::swap(&mut files.labels.b, &mut files.labels.c);
            }
            None => {
                std::mem::swap(&mut files.a, &mut files.b);
                std::mem::swap(&mut files.labels.a, &mut files.labels.b);
            }
        }
        let has_c = files.c.is_some();
        for document in &mut files.allow_missing {
            match (has_c, document.clone()) {
                (true, Document::B) => *document = Document::C,
                (true, Document::C) => *document = Document::B,
                (false, Document::A) => *document = Document::B,
                (false, Document::B) => *document = Document::A,
                _ => {}
            }
        }
        Some(files)
    }

    fn swap_sides(&mut self) {
        let Some(files) = self.swapped_files() else { return };
        if self.tab.may_discard_work() && !open_dialog::confirm_swap_sides() {
            return;
        }
        self.tab.form.set_files(&files);
        self.open_files(files);
    }

    fn reload(&mut self) {
        self.send(Command::Reload { confirmed: false }, Pending::Reload);
    }

    /// A/B/C reload from `path`; D only changes where it will be saved, and `None` makes it unnamed.
    fn change_path(&mut self, document: Document, path: Option<PathBuf>) {
        match (document, path) {
            (Document::D, path) => {
                self.send(Command::SetOutputPath(path), Pending::SetOutputPath);
            }
            (document, Some(path)) => {
                self.send(Command::LoadSource { document: document.clone(), path }, Pending::LoadSource(document));
            }
            (_, None) => {}
        }
    }

    fn output_accepts_tab(&self, ctx: &egui::Context) -> bool {
        matches!(self.tab.panes.caret, Some((Document::D, _)))
            && self.tab.mirror.as_ref().and_then(Mirror::output).is_some()
            && !self.tab_switch_blocked()
            && !egui::Popup::is_any_open(ctx)
            && !ctx.text_edit_focused()
    }


    fn keep_tab_in_output(&self, ctx: &egui::Context) {
        if self.output_accepts_tab(ctx) && ctx.input(|input| input.events.iter().any(|event| tab_key(event).is_some())) {
            // egui reads Tab for focus traversal before it gives the event to widgets.
            ctx.memory_mut(|memory| memory.move_focus(egui::FocusDirection::None));
        }
    }


    /// Keys go to the pane with the caret, unless a text field or dialog has the keyboard.
    fn handle_pane_keys(&mut self, ctx: &egui::Context) {
        let document = match self.tab.panes.caret {
            Some((document, _)) => document,
            None => return,
        };
        if self.tab.mirror.is_none() || self.close_confirmation.is_some() || self.open_dialog.is_some() || self.settings.is_some() || self.updater.update_window.is_some() || self.tab.eol_prompt.is_some() || ctx.text_edit_focused() {
            return;
        }
        let accepts_tab = self.output_accepts_tab(ctx);
        let events = ctx.input_mut(|input| {
            let events = input.events.clone();
            if accepts_tab {
                input.events.retain(|event| tab_key(event).is_none());
            }
            events
        });
        for event in events {
            match event {
                egui::Event::Key {
                    key: Key::A,
                    pressed: true,
                    modifiers,
                    ..
                } if modifiers.command => self.select_all(),
                event if accepts_tab && tab_key(&event).is_some() => self.tab_in_output(tab_key(&event) == Some(true)),
                egui::Event::Key {
                    key, pressed: true, modifiers, ..
                } => {
                    if self.tab.panes.strip_focused && modifiers.is_none() && matches!(key, Key::ArrowUp | Key::ArrowDown) {
                        self.move_strip_line(if key == Key::ArrowUp { -1 } else { 1 });
                    } else if let Some(motion) = motion_for(key, modifiers, self.tab.panes.page_rows) {
                        self.move_caret(motion, modifiers.shift);
                    } else if document == Document::D
                        && let Some(edit_key) = edit_key_for(key, modifiers)
                    {
                        self.edit_output(edit_key);
                    }
                }
                egui::Event::Text(text) if document == Document::D && !text.chars().any(char::is_control) => self.edit_output(EditKey::Insert(text)),
                egui::Event::Paste(text) if document == Document::D => self.edit_output(EditKey::Insert(text)),
                egui::Event::Copy => self.copy_selection(ctx),
                egui::Event::Cut => self.cut_selection(ctx),
                _ => {}
            }
        }
    }

    /// Moves the caret to the next line of the overview strip above (`direction` -1) or below (1), keeping its column.
    fn move_strip_line(&mut self, direction: isize) {
        self.dismiss_conflict_wrap();
        let Some(mirror) = self.tab.mirror.as_ref() else { return };
        let Some((document, position, void_row)) = overview::neighbor_press(mirror, &self.tab.panes, direction) else {
            return;
        };
        let Some(lines) = lines_of(mirror, document.clone()) else { return };
        let position = editing::clamp(lines, position);
        self.tab.panes.set_caret(document, Cursor::at(position), void_row);
        self.tab.panes.reveal_caret = true;
    }

    /// Moves the caret; `extend` (Shift) grows or shrinks the selection instead of dropping it.
    fn move_caret(&mut self, motion: Motion, extend: bool) {
        self.dismiss_conflict_wrap();
        let (document, cursor) = match self.tab.panes.caret {
            Some(caret) => caret,
            None => return,
        };
        let mirror = match self.tab.mirror.as_ref() {
            Some(mirror) => mirror,
            None => return,
        };
        let (lines, rows) = match (lines_of(mirror, document.clone()), rows_of(mirror, document.clone())) {
            (Some(lines), Some(rows)) => (lines, rows),
            _ => return,
        };
        let caret = Caret {
            cursor,
            void_row: self.tab.panes.void_row.clone(),
        };
        let mut moved = move_by_rows(lines, rows, caret.clone(), motion.clone(), extend);
        if self.tab.panes.strip_focused && !overview::stays_on_rows(mirror, &self.tab.panes, document.clone(), moved.0, moved.1.clone()) {
            let fallback = match motion {
                Motion::Right | Motion::WordRight => Motion::LineEnd,
                Motion::Left | Motion::WordLeft => Motion::LineStart,
                _ => return,
            };
            moved = move_by_rows(lines, rows, caret, fallback, extend);
            if !overview::stays_on_rows(mirror, &self.tab.panes, document.clone(), moved.0, moved.1.clone()) {
                return;
            }
        }
        self.tab.panes.set_caret(document, moved.0, moved.1);
        self.tab.panes.reveal_caret = true;
    }

    fn select_all(&mut self) {
        let document = match self.tab.panes.caret {
            Some((document, _)) => document,
            None => return,
        };
        if let Some(lines) = self.tab.mirror.as_ref().and_then(|mirror| lines_of(mirror, document.clone())) {
            let selection = match self.tab.panes.caret {
                Some((_, cursor)) if self.tab.panes.strip_focused => editing::line_text_at(lines, cursor.head.line),
                _ => editing::select_all(lines),
            };
            self.tab.panes.set_caret(document, selection, None);
        }
    }

    fn copy_selection(&self, ctx: &egui::Context) {
        let (document, cursor) = match self.tab.panes.caret {
            Some(caret) => caret,
            None => return,
        };
        if !cursor.has_selection() {
            return;
        }
        if let Some(lines) = self.tab.mirror.as_ref().and_then(|mirror| lines_of(mirror, document)) {
            ctx.copy_text(editing::selected_text(lines, cursor));
        }
    }

    /// Copies the selection of the caret, and deletes it when it is in D.
    fn cut_selection(&mut self, ctx: &egui::Context) {
        self.copy_selection(ctx);
        if self.tab.panes.caret.is_some_and(|(document, cursor)| document == Document::D && cursor.has_selection()) {
            self.edit_output(EditKey::Delete);
        }
    }

    /// Applies a key to D locally at once and sends the edit to the engine.
    fn edit_output(&mut self, key: EditKey) {
        self.dismiss_conflict_wrap();
        self.tab.panes.find.stale = true;
        let cursor = match self.tab.panes.caret {
            Some((Document::D, cursor)) => cursor,
            _ => return,
        };
        let mirror = match self.tab.mirror.as_mut() {
            Some(mirror) => mirror,
            None => return,
        };
        let Some(output) = mirror.output() else { return };
        if self.tab.panes.strip_focused && changes_line_structure(output.lines(), cursor, self.tab.panes.void_row.is_some(), &key) {
            return;
        }
        let target = match self.tab.panes.void_row {
            Some(row) if !cursor.has_selection() && cursor.head.column == 0 => mirror.empty_region_at_row(row),
            _ => None,
        };
        let edited = match target {
            Some(_) => editing::edit_on_void(output.lines(), cursor.head, &key),
            None => editing::edit_at(output.lines(), cursor, &key),
        };
        let (edit, caret) = match edited {
            Some(edited) => edited,
            None => return,
        };
        self.send_output_edit(&edit, target, Cursor::at(caret));
    }


    /// Tab or Shift+Tab in D: Tab replaces the selection with an indentation unless the selection spans lines, which indents them, and Shift+Tab outdents the selected lines or the caret's line.
    fn tab_in_output(&mut self, shift: bool) {
        let cursor = match self.tab.panes.caret {
            Some((Document::D, cursor)) => cursor,
            _ => return,
        };
        let output = match self.tab.mirror.as_ref().and_then(Mirror::output) {
            Some(output) => output,
            None => return,
        };
        let indentation = self.output_indentation(output.lines());
        let (start, end) = cursor.range();
        if !shift && start.line == end.line {
            let text = indentation.tab_text(output.lines(), cursor);
            self.edit_output(EditKey::Insert(text));
            return;
        }
        if self.tab.panes.void_row.is_some() && !cursor.has_selection() {
            return;
        }
        self.tab.panes.find.stale = true;
        if let Some((edit, cursor)) = editing::indent_lines(output.lines(), cursor, indentation, shift) {
            self.send_output_edit(&edit, None, cursor);
        }
    }


    /// Applies an edit to D locally at once, puts the caret at `cursor` and sends the edit to the engine. `target` is the empty region of a void row the edit types into.
    fn send_output_edit(&mut self, edit: &Edit, target: Option<usize>, cursor: Cursor) {
        self.dismiss_conflict_wrap();
        let mirror = match self.tab.mirror.as_mut() {
            Some(mirror) => mirror,
            None => return,
        };
        let command = match mirror.apply_local_edit(edit, target) {
            Some(command) => command,
            None => return,
        };
        self.tab.detected_indentation.set(None);
        self.tab.panes.set_caret(Document::D, cursor, None);
        self.tab.panes.reveal_caret = true;
        if let Some(id) = self.send(Command::EditOutput(command), Pending::Edit)
            && let Some(mirror) = self.tab.mirror.as_mut()
        {
            mirror.edit_sent(id);
        }
    }

    /// The region of the row the caret is on, in any pane.
    fn caret_region(&self) -> Option<usize> {
        let (document, cursor) = self.tab.panes.caret?;
        let rows = rows_of(self.tab.mirror.as_ref()?, document)?;
        rows.region_of_row(text_view::caret_row(
            rows,
            Caret {
                cursor,
                void_row: self.tab.panes.void_row.clone(),
            },
        ))
    }

    /// Asks the engine to move the current region from the caret's region.
    fn navigate(&mut self, to: Navigation) {
        self.dismiss_conflict_wrap();
        let Some(base) = self.tab.mirror.as_ref().and_then(Mirror::navigation_base) else { return };
        let from = self.caret_region();
        let include_alignments = self.view().alignment_stops;
        self.send(
            Command::Navigate {
                base,
                from,
                to,
                include_alignments,
            },
            Pending::Navigate(to),
        );
    }


    /// Navigates to the next (F7) or previous (Shift+F7) conflict across all open tabs, ignoring `stop_at_tab_ends`.
    /// Hitting the last (or first) conflict across all tabs shows an animated contrast popup near the caret and arms wrap-around;
    /// pressing the same shortcut again hides the popup immediately and wraps to the opposite end.
    fn navigate_conflict_across_tabs(&mut self, ctx: &egui::Context, forward: bool) {
        let to = if forward { Navigation::NextConflict } else { Navigation::PreviousConflict };
        let ids: Vec<usize> = self.tab_order.open_ids().collect();

        if self.conflict_wrap_armed == Some(forward) {
            self.dismiss_conflict_wrap();
            let target = if forward {
                ids.iter().find_map(|&id| self.tab_by_id(id)?.mirror.as_ref()?.edge_conflict(true).map(|region| (id, region)))
            } else {
                ids.iter().rev().find_map(|&id| self.tab_by_id(id)?.mirror.as_ref()?.edge_conflict(false).map(|region| (id, region)))
            };
            if let Some((tab_id, region)) = target {
                self.jump_to_tab_region(ctx, tab_id, region, to);
            } else {
                self.show_conflict_popup(ctx, conflict_popup::NO_CONFLICTS_TEXT);
            }
            return;
        }

        self.dismiss_conflict_wrap();

        if let Some(mirror) = self.tab.mirror.as_ref()
            && mirror.conflict_from(self.caret_region(), forward).is_some()
        {
            self.navigate(to);
            return;
        }

        let current_slot = ids.iter().position(|&id| id == self.tab.id).unwrap_or(0);
        let cross_tab = if forward {
            ids[current_slot + 1..].iter().find_map(|&id| self.tab_by_id(id)?.mirror.as_ref()?.edge_conflict(true).map(|region| (id, region)))
        } else {
            ids[..current_slot].iter().rev().find_map(|&id| self.tab_by_id(id)?.mirror.as_ref()?.edge_conflict(false).map(|region| (id, region)))
        };
        if let Some((tab_id, region)) = cross_tab {
            self.jump_to_tab_region(ctx, tab_id, region, to);
            return;
        }

        let has_any = ids
            .iter()
            .any(|&id| self.tab_by_id(id).and_then(|tab| tab.mirror.as_ref()).and_then(|mirror| mirror.edge_conflict(true)).is_some());
        if has_any {
            self.conflict_wrap_armed = Some(forward);
            let text = if forward { conflict_popup::NO_MORE_CONFLICTS_TEXT } else { conflict_popup::NO_PREVIOUS_CONFLICTS_TEXT };
            self.show_conflict_popup(ctx, text);
        } else {
            self.show_conflict_popup(ctx, conflict_popup::NO_CONFLICTS_TEXT);
        }
    }


    fn jump_to_tab_region(&mut self, ctx: &egui::Context, tab_id: usize, region: usize, to: Navigation) {
        if tab_id != self.tab.id {
            self.activate_tab(ctx, tab_id);
        }
        if let Some(base) = self.tab.mirror.as_ref().and_then(Mirror::navigation_base) {
            self.send(Command::SetCurrentRegion { base, region: Some(region) }, Pending::Navigate(to));
        }
    }


    fn show_conflict_popup(&mut self, ctx: &egui::Context, text: &str) {
        let now = ctx.input(|input| input.time);
        let anchor = self.tab.panes.caret_rect;
        self.conflict_popup = Some(ConflictPopup::new(text, now, anchor));
        ctx.request_repaint();
    }


    fn paint_conflict_popup(&mut self, ctx: &egui::Context) {
        let Some(popup) = self.conflict_popup.as_ref() else { return };
        let live_anchor = self.tab.panes.caret_rect;
        let fallback = self.tab.panes.first_pane_rect;
        let radius = self.view().corner_radius;
        if !popup.paint(ctx, live_anchor, fallback, radius) {
            self.conflict_popup = None;
        }
    }

    /// Toggles `document` in the region of the row with the caret, in any pane.
    fn choose_current(&mut self, document: Document) {
        if self.tab.panes.caret.is_none() {
            self.report_error("Put the caret in a region to choose for it".to_string());
            return;
        }
        let Some(region) = self.caret_region() else {
            self.report_error("The caret is not in a region".to_string());
            return;
        };
        self.choose_in(region, document);
    }

    /// Toggles `document` in `region`, whatever the caret is in: from a context menu or an Accept Button.
    fn choose_in(&mut self, region: usize, document: Document) {
        self.dismiss_conflict_wrap();
        let Some(mirror) = self.tab.mirror.as_ref() else { return };
        let Some(base) = mirror.choice_base() else { return };
        let Some(choice) = mirror.toggled_choice(region, document) else { return };
        self.send(Command::SetChoice { base, region, choice }, Pending::Choose(Some(region)));
    }

    /// Whether `document` is chosen for the region with the caret.
    fn chosen_at_caret(&self, document: Document) -> bool {
        let state = self.caret_region().zip(self.tab.mirror.as_ref()).and_then(|(region, mirror)| mirror.merge().get(region));
        state.is_some_and(|state| crate::mirror::chosen(state).contains(&document))
    }

    fn choose_for_unresolved(&mut self, document: Document) {
        self.dismiss_conflict_wrap();
        let Some(base) = self.tab.mirror.as_ref().and_then(Mirror::choice_base) else { return };
        self.send(Command::ChooseForUnresolved { base, document }, Pending::Choose(None));
    }

    fn choose_everywhere(&mut self, document: Document) {
        self.dismiss_conflict_wrap();
        let Some(base) = self.tab.mirror.as_ref().and_then(Mirror::choice_base) else { return };
        self.send(Command::ChooseEverywhere { base, document, confirmed: false }, Pending::ChooseEverywhere(base, document));
    }


    /// Marks the lines the selection touches in A, B or C.
    fn mark_selected_lines(&mut self) {
        let Some((document, cursor)) = self.tab.panes.caret else {
            self.report_error("Select lines in A, B or C to mark them for alignment".to_string());
            return;
        };
        let count = self.tab.mirror.as_ref().and_then(|mirror| lines_of(mirror, document.clone())).map_or(0, |lines| lines.count());
        let lines = if document == Document::D || self.tab.panes.void_row.is_some() {
            None
        } else {
            editing::selected_lines(cursor, count)
        };
        let lines = match (lines, self.tab.mirror.as_ref()) {
            (Some(lines), Some(mirror)) => Some(through_folds(mirror.folds(document.clone()), lines)),
            (lines, _) => lines,
        };
        match lines {
            Some(lines) => {
                self.send(Command::MarkAlignment { document, lines }, Pending::AlignmentEdit);
            }
            None => self.report_error("Select lines in A, B or C to mark them for alignment".to_string()),
        }
    }

    /// An anchor before the line with the caret in A, B or C; with the caret past the last line, at the end of the text.
    fn mark_anchor_at_caret(&mut self) {
        let Some((document, cursor)) = self.tab.panes.caret else {
            self.report_error("Put the caret in A, B or C to mark an anchor".to_string());
            return;
        };
        if document == Document::D {
            self.report_error("Put the caret in A, B or C to mark an anchor".to_string());
            return;
        }
        let count = self.tab.mirror.as_ref().and_then(|mirror| lines_of(mirror, document.clone())).map_or(0, |lines| lines.count());
        self.mark_anchor(document, cursor.head.line.min(count));
    }

    /// The function or method around the caret's line in A, B or C, from its signature to its closing line.
    fn mark_function_at_caret(&mut self) {
        let Some((document, cursor)) = self.tab.panes.caret.clone() else {
            self.report_error("Put the caret in a function in A, B or C to mark it".to_string());
            return;
        };
        if document == Document::D {
            self.report_error("Put the caret in a function in A, B or C to mark it".to_string());
            return;
        }
        let language = self.tab.language.current().name().to_string();
        self.send(Command::MarkFunctionAlignment { document, line: cursor.head.line.clone(), language }, Pending::AlignmentEdit);
    }

    /// An anchor before line `position`: a position between two lines, which may be the end of the text.
    fn mark_anchor(&mut self, document: Document, position: usize) {
        self.send(
            Command::MarkAlignment {
                document,
                lines: position..position,
            },
            Pending::AlignmentEdit,
        );
    }

    fn apply_alignments(&mut self) {
        if self.tab.mirror.as_ref().is_some_and(|mirror| mirror.alignments().changed) {
            self.send(Command::ApplyAlignments { confirmed: false }, Pending::ApplyAlignments);
        } else {
            self.report_info("The marks give the alignments already applied");
        }
    }

    /// Opens the Heuristics Alignment window with the options it was last closed with, and asks the engine for its matches at once.
    fn open_heuristics(&mut self) {
        self.open_heuristics_window(None);
    }


    /// Opens the Heuristics Alignment window for what lies inside the innermost applied alignment around the caret.
    fn open_heuristics_inside(&mut self) {
        let number = match (self.tab.panes.caret, self.tab.mirror.as_ref()) {
            (Some((document, cursor)), Some(mirror)) if document != Document::D && self.tab.panes.void_row.is_none() => {
                innermost_applied_alignment(mirror.alignments(), document, cursor.head.line, mirror.documents().len().min(3))
            }
            _ => None,
        };
        match number {
            Some(number) => self.open_heuristics_window(Some(number)),
            None => self.report_error(INSIDE_ALIGNMENT_HINT.to_string()),
        }
    }


    fn open_heuristics_window(&mut self, within: Option<u32>) {
        let Some(mirror) = self.tab.mirror.as_ref() else { return };
        let options = HeuristicOptions {
            extractor: self.view().heuristic_extractor.clone(),
            ..self.config.heuristics.clone()
        };
        let documents = mirror.documents().len().min(3);
        let dialog = HeuristicsDialog::new(options, self.tab.language.current().name(), documents);
        self.tab.heuristics = Some(match within {
            Some(number) => dialog.inside(number),
            None => dialog,
        });
        self.find_heuristic_matches();
    }


    fn find_heuristic_matches(&mut self) {
        let Some(dialog) = self.tab.heuristics.as_mut() else { return };
        dialog.start_search();
        let command = Command::ProposeHeuristicAlignments {
            language: dialog.language().to_string(),
            options: dialog.options.clone(),
            within: dialog.within(),
            model: self.view().ai_model,
        };
        self.send(command, Pending::HeuristicPropose);
    }


    fn show_heuristics(&mut self, ctx: &egui::Context) {
        let Some(dialog) = self.tab.heuristics.as_mut() else { return };
        dialog.set_waiting_for(if dialog.options.use_ai { ai_loading_text(&self.ai_status.state) } else { None });
        let mut action = None;
        let spec = DialogSpec { id: "heuristics_dialog", title: "Heuristics Alignment", width: heuristics_dialog::DIALOG_WIDTH, closable: true, resizable: None };
        let closed = self.dialogs.show(ctx, &spec, |ui| action = dialog.show(ui));
        if action.is_none() && closed {
            action = Some(HeuristicsAction::Cancel);
        }
        let Some(action) = action else { return };
        let use_ai = dialog.options.use_ai;
        self.config.heuristics = dialog.options.clone();
        let within = dialog.within();
        self.save_config(false);
        match action {
            HeuristicsAction::Find => self.find_heuristic_matches(),
            HeuristicsAction::Align(alignments) => {
                self.tab.heuristics = None;
                self.apply_heuristics(alignments, within, use_ai);
            }
            HeuristicsAction::Cancel => {
                let searching = self.tab.heuristics.take().is_some_and(|dialog| dialog.is_searching());
                if searching {
                    self.cancel_active_job();
                }
            }
        }
    }


    fn apply_heuristics(&mut self, alignments: Vec<Vec<std::ops::Range<usize>>>, within: Option<u32>, use_ai: bool) {
        self.send(Command::ApplyHeuristicAlignments { alignments: alignments.clone(), confirmed: false, within }, Pending::HeuristicApply(alignments, within, use_ai));
    }


    fn toggle_ai(&mut self) {
        match self.ai_status.state {
            AiState::Unloaded => {
                let model = self.view().ai_model;
                self.send(Command::LoadAi { model, download: false }, Pending::AiControl);
            }
            AiState::Loading { .. } | AiState::Loaded { .. } => {
                self.send(Command::UnloadAi, Pending::AiControl);
            }
        }
    }


    /// Loads the selected model and downloads what is missing, which the user has agreed to.
    fn download_ai(&mut self) {
        let model = self.view().ai_model;
        self.send(Command::LoadAi { model, download: true }, Pending::AiControl);
    }


    /// Resolving waits until the model is downloaded and loaded.
    fn download_ai_and_resolve(&mut self, region: Option<usize>) {
        self.download_ai();
        match region {
            Some(region) => self.resolve_region_with_ai(region),
            None => self.resolve_all_conflicts_with_ai(),
        }
    }


    fn select_ai_model(&mut self, model: AiModel) {
        if self.config.view.ai_model == model && self.view().ai_model == model {
            return;
        }
        self.change_view(|view| view.ai_model = model);
        if matches!(self.ai_status.state, AiState::Loading { .. } | AiState::Loaded { .. }) {
            self.send(Command::LoadAi { model, download: false }, Pending::AiControl);
        }
    }


    fn resolve_current_with_ai(&mut self) {
        if !self.is_merge() {
            return;
        }
        let Some(region) = self.caret_region().or_else(|| self.tab.mirror.as_ref().and_then(Mirror::current_region)) else {
            self.report_error("The caret is not in a region".to_string());
            return;
        };
        self.resolve_region_with_ai(region);
    }


    fn resolve_region_with_ai(&mut self, region: usize) {
        self.dismiss_conflict_wrap();
        let Some(base) = self.tab.mirror.as_ref().and_then(Mirror::choice_base) else { return };
        let language = self.tab.language.current().name().to_string();
        let model = self.view().ai_model;
        self.send(Command::ResolveConflictWithAi { base, region, language, model }, Pending::AiResolve(Some(region)));
    }


    fn resolve_all_conflicts_with_ai(&mut self) {
        if !self.is_merge() {
            return;
        }
        let Some(mirror) = self.tab.mirror.as_ref() else { return };
        if mirror.unresolved_count() == 0 {
            self.report_info("No unresolved conflicts left");
            return;
        }
        let Some(base) = mirror.choice_base() else { return };
        let language = self.tab.language.current().name().to_string();
        let model = self.view().ai_model;
        self.send(Command::ResolveAllConflictsWithAi { base, language, model }, Pending::AiResolve(None));
    }

    fn clear_alignments(&mut self) {
        if self.tab.mirror.as_ref().is_some_and(|mirror| !mirror.alignments().marks.is_empty()) {
            self.send(Command::ClearAlignmentMarks, Pending::AlignmentEdit);
        } else {
            self.report_info("There are no alignment marks");
        }
    }

    /// A, B and, in a 3-way merge, C: the documents a choice can take hunks from.
    fn choosable(&self) -> Vec<Document> {
        if !self.is_merge() {
            return Vec::new();
        }
        let count = self.tab.mirror.as_ref().map_or(0, |mirror| mirror.documents().len());
        Document::ALL.iter().take(count.min(3)).cloned().collect()
    }

    /// Undo and redo act on D, wherever the caret is. While a text field has the keyboard, they are left to the field.
    fn undo_redo(&mut self, ctx: &egui::Context, command: Command) {
        if self.is_merge() && !ctx.text_edit_focused() {
            self.dismiss_conflict_wrap();
            self.send(command, Pending::UndoRedo);
        }
    }

    fn handle_shortcuts(&mut self, ctx: &egui::Context) {
        if ctx.input_mut(|input| input.consume_shortcut(&COMMAND_PALETTE_SHORTCUT)) {
            self.run_command(ctx, UiCommand::CommandPalette);
        }
        if ctx.input_mut(|input| input.consume_shortcut(&KEYBOARD_SHORTCUTS_SHORTCUT)) {
            self.run_command(ctx, UiCommand::KeyboardShortcuts);
        }
        if !ctx.text_edit_focused() {
            if ctx.input_mut(|input| input.consume_shortcut(&REDO_SHORTCUT)) {
                self.undo_redo(ctx, Command::Redo);
            }
            if self.tab.mirror.is_some() {
                if ctx.input_mut(|input| input.consume_shortcut(&MARK_FUNCTION_SHORTCUT)) {
                    self.mark_function_at_caret();
                }
                if ctx.input_mut(|input| input.consume_shortcut(&MARK_LINES_SHORTCUT)) {
                    self.mark_selected_lines();
                }
                if ctx.input_mut(|input| input.consume_shortcut(&CLEAR_ALIGNMENTS_SHORTCUT)) {
                    self.clear_alignments();
                }
                if ctx.input_mut(|input| input.consume_shortcut(&APPLY_ALIGNMENTS_SHORTCUT)) {
                    self.apply_alignments();
                }
                if ctx.input_mut(|input| input.consume_shortcut(&HEURISTICS_INSIDE_SHORTCUT)) {
                    self.open_heuristics_inside();
                }
                if ctx.input_mut(|input| input.consume_shortcut(&HEURISTICS_SHORTCUT)) {
                    self.open_heuristics();
                }
            }
            if ctx.input_mut(|input| input.consume_shortcut(&UNDO_SHORTCUT)) {
                self.undo_redo(ctx, Command::Undo);
            }
            let choosable = self.choosable();
            for (document, shortcut) in CHOOSE_SHORTCUTS.iter().filter(|(document, _)| choosable.contains(document)) {
                let everywhere = KeyboardShortcut::new(shortcut.modifiers.plus(Modifiers::SHIFT), shortcut.logical_key);
                if ctx.input_mut(|input| input.consume_shortcut(&everywhere)) {
                    self.choose_everywhere(document.clone());
                } else if ctx.input_mut(|input| input.consume_shortcut(shortcut)) {
                    self.choose_current(document.clone());
                }
            }
            if self.is_merge() && ctx.input_mut(|input| input.consume_shortcut(&RESOLVE_WITH_AI_SHORTCUT)) {
                self.resolve_current_with_ai();
            }
            if self.tab.mirror.is_some() {
                for (to, _, shortcut, alternate) in NAVIGATION_SHORTCUTS.iter() {
                    if ctx.input_mut(|input| {
                        let primary_pressed = input.consume_shortcut(shortcut);
                        let alternate_pressed = input.consume_shortcut(alternate);
                        primary_pressed || alternate_pressed
                    }) {
                        self.navigate(to.clone());
                    }
                }
            }
        }
        if !self.tab_switch_blocked() && self.tab_drag.is_none() && self.has_any_session() {
            if ctx.input_mut(|input| input.consume_shortcut(&PREVIOUS_CONFLICT_ALL_TABS_SHORTCUT)) {
                self.navigate_conflict_across_tabs(ctx, false);
            } else if ctx.input_mut(|input| input.consume_shortcut(&NEXT_CONFLICT_ALL_TABS_SHORTCUT)) {
                self.navigate_conflict_across_tabs(ctx, true);
            }
        }
        if self.conflict_popup.is_some()
            && !self.tab.panes.find.open
            && !self.tab.panes.go_to_line.open
            && self.palette.is_none()
            && !self.tab_switch_blocked()
            && ctx.input_mut(|input| input.consume_key(Modifiers::NONE, Key::Escape))
        {
            self.dismiss_conflict_wrap();
        }
        if self.tab.mirror.is_some() {
            if ctx.input_mut(|input| input.consume_shortcut(&FIND_PREVIOUS_SHORTCUT)) {
                self.find_step(ctx, false);
            }
            if ctx.input_mut(|input| input.consume_shortcut(&FIND_NEXT_SHORTCUT)) {
                self.find_step(ctx, true);
            }
            if ctx.input_mut(|input| input.consume_shortcut(&FIND_SHORTCUT)) {
                self.open_find();
            }
            if self.is_merge() && ctx.input_mut(|input| input.consume_shortcut(&REPLACE_SHORTCUT)) {
                self.open_replace();
            }
            if ctx.input_mut(|input| input.consume_shortcut(&GO_TO_LINE_SHORTCUT)) {
                self.open_go_to_line();
            }
            if ctx.input_mut(|input| input.consume_shortcut(&RELOAD_SHORTCUT)) {
                self.reload();
            }
        }
        if ctx.input_mut(|input| input.consume_shortcut(&OPEN_SHORTCUT)) {
            self.open_form();
        }
        if ctx.input_mut(|input| input.consume_shortcut(&SAVE_AS_SHORTCUT)) {
            self.save_as();
        }
        if ctx.input_mut(|input| input.consume_shortcut(&SAVE_SHORTCUT)) && self.is_merge() {
            self.save();
        }
        if ctx.input_mut(|input| input.consume_shortcut(&EXIT_SHORTCUT)) {
            self.exit(ctx, false);
        }
        if ctx.input_mut(|input| input.consume_shortcut(&SETTINGS_SHORTCUT)) {
            self.open_settings(ctx);
        }
        if ctx.input_mut(|input| input.consume_shortcut(&MINIMAP_SHORTCUT)) {
            self.toggle_minimap();
        }
        if ctx.input_mut(|input| input.consume_shortcut(&INDEPENDENT_SCROLL_SHORTCUT)) {
            self.toggle_independent_scroll();
        }
        if ctx.input_mut(|input| input.consume_shortcut(&IGNORE_WHITESPACE_SHORTCUT)) {
            self.toggle_ignore_whitespace();
        }
        if self.tab.mirror.is_some() && !ctx.text_edit_focused() {
            if ctx.input_mut(|input| input.consume_shortcut(&FOLD_ALL_SHORTCUT)) {
                self.fold_all(true);
            }
            if ctx.input_mut(|input| input.consume_shortcut(&UNFOLD_ALL_SHORTCUT)) {
                self.fold_all(false);
            }
            if ctx.input_mut(|input| input.consume_shortcut(&FOLD_SHORTCUT)) {
                self.fold_at_caret();
            }
            if ctx.input_mut(|input| input.consume_shortcut(&UNFOLD_SHORTCUT)) {
                self.unfold_at_caret();
            }
        }
    }

    /// Asks where to show the alignment the last mark completed, when the documents disagree on its order. The answer is a `PlaceAlignment` unless the user keeps the suggestion, which is in effect already.
    fn show_inset_prompt(&mut self, ctx: &egui::Context) {
        let Some(choice) = self.tab.inset_prompt.as_ref() else { return };
        let mut answer = None;
        let spec = DialogSpec { id: "inset_dialog", title: "Alignment Placement", width: inset_dialog::DIALOG_WIDTH, closable: true, resizable: None };
        let closed = self.dialogs.show(ctx, &spec, |ui| answer = inset_dialog::show(ui, choice));
        if answer.is_none() && closed {
            answer = Some(InsetAnswer::Keep);
        }
        if let Some(answer) = answer {
            self.answer_inset_prompt(answer);
        }
    }

    fn answer_inset_prompt(&mut self, answer: InsetAnswer) {
        let Some(choice) = self.tab.inset_prompt.take() else { return };
        if let InsetAnswer::Place(slot) = answer {
            self.send(Command::PlaceAlignment { number: choice.number, slot }, Pending::AlignmentEdit);
        }
    }

    /// Asks for the output's line ending style when the user saved while the sources disagree. A style sets it and then saves; closing the window saves nothing.
    fn show_eol_prompt(&mut self, ctx: &egui::Context) {
        if self.tab.eol_prompt.is_none() {
            return;
        }
        let mut answer = None;
        let spec = DialogSpec { id: "eol_dialog", title: "Line Endings", width: eol::DIALOG_WIDTH, closable: true, resizable: None };
        let closed = self.dialogs.show(ctx, &spec, |ui| answer = eol::show_dialog(ui));
        if answer.is_none() && closed {
            answer = Some(EolAnswer::Cancel);
        }
        if let Some(answer) = answer {
            self.answer_eol_prompt(answer);
        }
    }

    fn answer_eol_prompt(&mut self, answer: EolAnswer) {
        let Some(save) = self.tab.eol_prompt.take() else { return };
        let EolAnswer::Use(style) = answer else { return };
        self.send(Command::SetOutputEol(style), Pending::SetOutputEol);
        match save {
            PendingSave::Save => self.send(Command::Save, Pending::Save),
            PendingSave::SaveAs(path) => self.send(Command::SaveAs(path), Pending::Save),
        };
    }

    fn show_settings(&mut self, ctx: &egui::Context) {
        let families = self.font_scan.families();
        let dialog = match self.settings.as_mut() {
            Some(dialog) => dialog,
            None => return,
        };
        let mut action = None;
        let spec = DialogSpec { id: "settings_dialog", title: "Settings", width: settings_dialog::DIALOG_WIDTH, closable: true, resizable: Some(settings_dialog::RESIZABLE) };
        let closed = self.dialogs.show(ctx, &spec, |ui| {
            action = dialog.show(ui, families);
        });
        if action.is_none() && closed {
            action = Some(SettingsAction::Cancel);
        }
        let draft = dialog.draft().clone();
        match action {
            Some(SettingsAction::OpenConfigFile) => self.open_config_file(),
            Some(action) => self.close_settings(ctx, action),
            None if self.applied_view.as_ref() != Some(&draft) => self.apply_view(ctx, &draft),
            None => {}
        }
    }

    fn show_menu(&mut self, ui: &mut egui::Ui) {
        let c_choosable = self.choosable().contains(&Document::C);
        let mut toggle_ai = false;
        let mut pick_model = None;
        let ai_model = self.view().ai_model;
        let ai_status = self.ai_status.clone();
        egui::Panel::top("menu_bar").show_separator_line(false).show(ui, |ui| {
            egui::MenuBar::new().ui(ui, |ui| {
                for menu in Group::MENUS {
                    ui.menu_button(menu.name(), |ui| {
                        for item in ui_commands::menu_items(menu.clone(), c_choosable, cfg!(windows)) {
                            match item {
                                Some(command) => self.show_menu_item(ui, command),
                                None => {
                                    ui.separator();
                                }
                            }
                        }
                    });
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let (clicked, chosen) = show_ai_toggle_button(ui, ai_model, &ai_status);
                    if clicked {
                        toggle_ai = true;
                    }
                    pick_model = chosen;
                });
            });
        });
        if matches!(ai_status.state, AiState::Loading { .. }) {
            ui.ctx().request_repaint_after(std::time::Duration::from_millis(120));
        }
        if let Some(model) = pick_model {
            self.select_ai_model(model);
        } else if toggle_ai {
            self.toggle_ai();
        }
    }

    /// One menu item, built from the command's info and state: a checkbox for a toggle, otherwise a button with its shortcuts.
    fn show_menu_item(&mut self, ui: &mut egui::Ui, command: UiCommand) {
        let info = command.info();
        let state = self.command_state(command.clone());
        let shortcut = ui_commands::shortcut_text(ui.ctx(), &info.shortcuts);
        let clicked = match state.checked {
            Some(mut checked) => {
                let response = ui.add_enabled(state.enabled, egui::Checkbox::new(&mut checked, info.label.as_str()));
                match info.hint {
                    Some(hint) if shortcut.is_empty() => response.on_hover_text(hint).clicked(),
                    Some(hint) => response.on_hover_text(hint_with_shortcut(hint, &shortcut)).clicked(),
                    None => response.clicked(),
                }
            }
            None => {
                let mut button = egui::Button::new(info.label.as_str());
                if !shortcut.is_empty() {
                    button = button.shortcut_text(shortcut);
                }
                let mut response = ui.add_enabled(state.enabled, button);
                if let Some(hint) = info.hint {
                    response = response.on_hover_text(hint);
                }
                if let Some(hint) = state.disabled_hint {
                    response = response.on_disabled_hover_text(hint);
                }
                response.clicked()
            }
        };
        if clicked {
            if state.checked.is_none() {
                ui.close();
            }
            let ctx = ui.ctx().clone();
            self.run_command(&ctx, command);
        }
    }

    /// Whether a UI command can run now, and whether a toggle is on. The menus, the command palette and `run_command` all go by it.
    fn command_state(&self, command: UiCommand) -> CommandState {
        let has_session = self.tab.mirror.is_some();
        let is_merge = self.is_merge();
        let mut state = CommandState { enabled: true, checked: None, disabled_hint: None };
        match command {
            UiCommand::Exit | UiCommand::Settings | UiCommand::About | UiCommand::CheckForUpdates => {}
            UiCommand::Open => state.enabled = !self.tab_switch_blocked(),
            UiCommand::Reload | UiCommand::Find | UiCommand::FindNext | UiCommand::FindPrevious | UiCommand::GoToLine | UiCommand::Navigate(_) => state.enabled = has_session,
            UiCommand::PreviousConflictAcrossTabs | UiCommand::NextConflictAcrossTabs => {
                state.enabled = self.has_any_session() && !self.tab_switch_blocked() && self.tab_drag.is_none();
            }
            UiCommand::Replace => {
                state.enabled = is_merge;
                state.disabled_hint = Some("Replace works in the output of a merge");
            }
            UiCommand::SwapSides => state.enabled = has_session && !self.is_opening(),
            UiCommand::CopyPath | UiCommand::CopyFileName | UiCommand::RevealFile => {
                state.enabled = self.caret_document_with_path().is_some();
                state.disabled_hint = Some("Put the caret in the pane of a document that has a path");
            }
            UiCommand::MarkLines | UiCommand::MarkFunction | UiCommand::MarkAnchor | UiCommand::Heuristics | UiCommand::HeuristicsInside => state.enabled = has_session,
            UiCommand::Fold | UiCommand::Unfold | UiCommand::FoldAll | UiCommand::UnfoldAll => state.enabled = has_session,
            UiCommand::Save | UiCommand::SaveAs => {
                state.enabled = is_merge && self.tab.mirror.as_ref().is_some_and(|mirror| mirror.unresolved_count() == 0);
                state.disabled_hint = Some(UNSAVABLE_HINT);
            }
            UiCommand::CloseTab => state.enabled = !self.background.is_empty() && !self.tab.is_saving(),
            UiCommand::ReopenTab => state.enabled = !self.closed_tabs.is_empty() && !self.tab_switch_blocked(),
            UiCommand::Undo | UiCommand::Redo => state.enabled = is_merge,
            UiCommand::ChooseHere(document) | UiCommand::ChooseEverywhere(document) | UiCommand::ChooseForUnresolved(document) => state.enabled = self.choosable().contains(&document),
            UiCommand::ResolveWithAi => state.enabled = is_merge,
            UiCommand::ResolveAllWithAi => state.enabled = is_merge && self.tab.mirror.as_ref().is_some_and(|mirror| mirror.unresolved_count() > 0),
            UiCommand::ToggleAi => {
                state.enabled = true;
                state.checked = Some(!matches!(self.ai_status.state, AiState::Unloaded));
            }
            UiCommand::ApplyAlignments => {
                state.enabled = self.tab.mirror.as_ref().is_some_and(|mirror| mirror.alignments().changed);
                state.disabled_hint = Some("The marks give the alignments already applied");
            }
            UiCommand::ClearAlignments => state.enabled = self.tab.mirror.as_ref().is_some_and(|mirror| !mirror.alignments().marks.is_empty()),
            UiCommand::ToggleVoidSpace => {
                state.enabled = is_merge;
                state.checked = Some(self.view().align_output);
            }
            UiCommand::ToggleMinimap => state.checked = Some(self.view().show_minimap),
            UiCommand::ToggleOverviewStrip => state.checked = Some(self.view().show_overview_strip),
            UiCommand::ToggleIndependentScroll => state.checked = Some(self.view().independent_scroll),
            UiCommand::ToggleIgnoreWhitespace => {
                state.enabled = has_session;
                state.checked = Some(self.ignores_whitespace());
            }
            UiCommand::ToggleSyntaxHighlighting => state.checked = Some(self.view().syntax_highlighting),
            UiCommand::ToggleStickyHeaders => state.checked = Some(self.view().show_sticky_headers),
            UiCommand::AddToStartMenu => state.enabled = cfg!(windows) && self.shortcut_install.is_none(),
            UiCommand::ToggleAutomaticUpdates => state.checked = Some(self.config.updates.check_automatically),
            UiCommand::KeyboardShortcuts | UiCommand::Messages => state.enabled = !self.tab_switch_blocked(),
            UiCommand::CommandPalette => state.enabled = self.palette.is_some() || !self.tab_switch_blocked(),
            UiCommand::PreviousTab | UiCommand::NextTab | UiCommand::MoveTabLeft | UiCommand::MoveTabRight => state.enabled = !self.background.is_empty() && !self.tab_switch_blocked() && self.tab_drag.is_none(),
            UiCommand::SwitchSourceHeader => {
                state.enabled = !self.tab_switch_blocked() && self.tab_drag.is_none() && self.related_source_header_tab(self.tab.id).is_some();
            }
        }
        state
    }

    /// Runs a UI command as its menu item does; a command that can't run now is ignored.
    fn run_command(&mut self, ctx: &egui::Context, command: UiCommand) {
        if !self.command_state(command.clone()).enabled {
            return;
        }
        match command {
            UiCommand::Open => self.open_form(),
            UiCommand::Reload => self.reload(),
            UiCommand::SwapSides => self.swap_sides(),
            UiCommand::CopyPath | UiCommand::CopyFileName | UiCommand::RevealFile => {
                if let Some(document) = self.caret_document_with_path() {
                    match command {
                        UiCommand::RevealFile => self.reveal(document),
                        command => self.copy_path(ctx, document, command == UiCommand::CopyFileName),
                    }
                }
            }
            UiCommand::Save => self.save(),
            UiCommand::SaveAs => self.save_as(),
            UiCommand::CloseTab => {
                self.close_tab_requested = true;
                ctx.request_repaint();
            }
            UiCommand::ReopenTab => self.reopen_tab(ctx),
            UiCommand::Exit => self.exit(ctx, false),
            UiCommand::Undo => self.undo_redo(ctx, Command::Undo),
            UiCommand::Redo => self.undo_redo(ctx, Command::Redo),
            UiCommand::Find => self.open_find(),
            UiCommand::Replace => self.open_replace(),
            UiCommand::FindNext => self.find_step(ctx, true),
            UiCommand::FindPrevious => self.find_step(ctx, false),
            UiCommand::GoToLine => self.open_go_to_line(),
            UiCommand::ChooseHere(document) => self.choose_current(document),
            UiCommand::ChooseEverywhere(document) => self.choose_everywhere(document),
            UiCommand::ChooseForUnresolved(document) => self.choose_for_unresolved(document),
            UiCommand::ResolveWithAi => self.resolve_current_with_ai(),
            UiCommand::ResolveAllWithAi => self.resolve_all_conflicts_with_ai(),
            UiCommand::ToggleAi => self.toggle_ai(),
            UiCommand::Navigate(to) => self.navigate(to),
            UiCommand::PreviousConflictAcrossTabs => self.navigate_conflict_across_tabs(ctx, false),
            UiCommand::NextConflictAcrossTabs => self.navigate_conflict_across_tabs(ctx, true),
            UiCommand::MarkLines => self.mark_selected_lines(),
            UiCommand::MarkFunction => self.mark_function_at_caret(),
            UiCommand::MarkAnchor => self.mark_anchor_at_caret(),
            UiCommand::ApplyAlignments => self.apply_alignments(),
            UiCommand::Heuristics => self.open_heuristics(),
            UiCommand::HeuristicsInside => self.open_heuristics_inside(),
            UiCommand::ClearAlignments => self.clear_alignments(),
            UiCommand::ToggleVoidSpace => self.toggle_void_space(),
            UiCommand::ToggleMinimap => self.toggle_minimap(),
            UiCommand::ToggleOverviewStrip => self.toggle_overview_strip(),
            UiCommand::ToggleIndependentScroll => self.toggle_independent_scroll(),
            UiCommand::Fold => self.fold_at_caret(),
            UiCommand::Unfold => self.unfold_at_caret(),
            UiCommand::FoldAll => self.fold_all(true),
            UiCommand::UnfoldAll => self.fold_all(false),
            UiCommand::ToggleIgnoreWhitespace => self.toggle_ignore_whitespace(),
            UiCommand::ToggleSyntaxHighlighting => self.toggle_syntax_highlighting(),
            UiCommand::ToggleStickyHeaders => self.toggle_sticky_headers(),
            UiCommand::Settings => self.open_settings(ctx),
            UiCommand::AddToStartMenu => self.begin_shortcut_install(ctx),
            UiCommand::About => self.updater.update_window = Some(UpdateWindow::About),
            UiCommand::KeyboardShortcuts => self.shortcuts_dialog = Some(ShortcutsDialog::default()),
            UiCommand::Messages => self.messages_open = true,
            UiCommand::CommandPalette => self.palette = if self.palette.is_some() { None } else { Some(PaletteState::default()) },
            UiCommand::CheckForUpdates => self.updater.begin_update_check(ctx, true),
            UiCommand::ToggleAutomaticUpdates => {
                self.config.updates.check_automatically = !self.config.updates.check_automatically;
                self.save_config(false);
            }
            UiCommand::PreviousTab => self.switch_tab(ctx, false),
            UiCommand::NextTab => self.switch_tab(ctx, true),
            UiCommand::MoveTabLeft => self.move_active_tab(ctx, false),
            UiCommand::MoveTabRight => self.move_active_tab(ctx, true),
            UiCommand::SwitchSourceHeader => self.switch_source_header(ctx),
        }
    }

    /// The command palette below `top_center`: every UI command with its state, to filter and run. Running a command closes it.
    fn show_palette(&mut self, ctx: &egui::Context, top_center: egui::Pos2) {
        let Some(mut palette) = self.palette.take() else { return };
        let entries: Vec<PaletteEntry> = ui_commands::all(cfg!(windows))
            .into_iter()
            .filter(|command| *command != UiCommand::CommandPalette)
            .map(|command| {
                let info = command.info();
                let state = self.command_state(command.clone());
                PaletteEntry { command, group: info.group.name(), shortcut: ui_commands::shortcut_text(ctx, &info.shortcuts), label: info.label, enabled: state.enabled, checked: state.checked }
            })
            .collect();
        match command_palette::show(ctx, top_center, &mut palette, &entries) {
            Some(PaletteEvent::Run(command)) => self.run_command(ctx, command),
            Some(PaletteEvent::Close) => {}
            None => self.palette = Some(palette),
        }
    }

    fn show_shortcuts(&mut self, ctx: &egui::Context) {
        let Some(dialog) = self.shortcuts_dialog.as_mut() else { return };
        let rows = shortcuts_dialog::rows(ctx, cfg!(windows));
        let mut close = false;
        let spec = DialogSpec { id: "shortcuts_dialog", title: "Keyboard Shortcuts", width: shortcuts_dialog::DIALOG_WIDTH, closable: true, resizable: None };
        let closed = self.dialogs.show(ctx, &spec, |ui| close |= shortcuts_dialog::show(ui, dialog, &rows));
        if close || closed {
            self.shortcuts_dialog = None;
        }
    }

    /// The Messages window. Showing it is seeing the errors, so the status bar stops counting them.
    fn show_messages(&mut self, ctx: &egui::Context) {
        if !self.messages_open {
            return;
        }
        self.messages.mark_seen();
        let now = Instant::now();
        let mut event = None;
        let spec = DialogSpec { id: "messages_dialog", title: "Messages", width: messages::DIALOG_WIDTH, closable: true, resizable: Some(messages::RESIZABLE) };
        let closed = self.dialogs.show(ctx, &spec, |ui| event = messages::show(ui, &self.messages, now));
        match event {
            Some(MessagesEvent::Copy) => ctx.copy_text(self.messages.text(now)),
            Some(MessagesEvent::Clear) => self.messages.clear(),
            Some(MessagesEvent::Close) => self.messages_open = false,
            None if closed => self.messages_open = false,
            None => {}
        }
        // The ages go by the minute.
        ctx.request_repaint_after(std::time::Duration::from_secs(20));
    }

    /// The strip under the menu bar: the void space toggle of the output pane, the overview strip, minimap, independent scrolling and ignore whitespace toggles.
    fn show_toolbar(&mut self, ui: &mut egui::Ui) {
        let is_merge = self.is_merge();
        let on = self.view().align_output;
        let overview_on = self.view().show_overview_strip;
        let mut toggled = false;
        let mut overview_toggled = false;
        let mut minimap_toggled = false;
        let minimap_on = self.view().show_minimap;
        let independent_on = self.view().independent_scroll;
        let mut independent_toggled = false;
        let ignore_whitespace_on = self.ignores_whitespace();
        let mut ignore_whitespace_toggled = false;
        let mut clicked_command = None;
        let merge_buttons: Vec<(UiCommand, String, bool, bool, Icon)> = [(Navigation::PreviousConflict, "Prev Conflict", icons::PREVIOUS_CONFLICT), (Navigation::NextConflict, "Next Conflict", icons::NEXT_CONFLICT)]
            .into_iter()
            .map(|(to, label, icon)| (UiCommand::Navigate(to), label.to_string(), false, is_merge, icon))
            .chain(Document::ALL.iter().take(3).map(|document| {
                let command = UiCommand::ChooseHere(document.clone());
                let enabled = self.command_state(command.clone()).enabled;
                (command, document.letter().to_string(), self.chosen_at_caret(document.clone()), enabled, icons::CHOOSE)
            }))
            .collect();
        let mut frame = egui::Frame::side_top_panel(ui.style());
        frame.inner_margin.bottom *= 2;
        egui::Panel::top("toolbar").show_separator_line(false).frame(frame).show(ui, |ui| {
            ui.horizontal(|ui| {
                let response = toolbar_toggle(ui, VOID_TOGGLE_LABEL, on, is_merge, icons::SHOW_VOID).on_hover_text(VOID_TOGGLE_HINT);
                if is_merge && response.clicked() {
                    toggled = true;
                }
                if toolbar_toggle(ui, OVERVIEW_TOGGLE_LABEL, overview_on, true, icons::OVERVIEW)
                    .on_hover_text(OVERVIEW_TOGGLE_HINT)
                    .clicked()
                {
                    overview_toggled = true;
                }
                if toolbar_toggle(ui, MINIMAP_TOGGLE_LABEL, minimap_on, true, icons::MINIMAP)
                    .on_hover_text(hint_with_shortcut(MINIMAP_TOGGLE_HINT, &ui.ctx().format_shortcut(&MINIMAP_SHORTCUT)))
                    .clicked()
                {
                    minimap_toggled = true;
                }
                if toolbar_toggle(ui, INDEPENDENT_SCROLL_TOGGLE_LABEL, independent_on, true, icons::INDEPENDENT_SCROLL)
                    .on_hover_text(hint_with_shortcut(INDEPENDENT_SCROLL_TOGGLE_HINT, &ui.ctx().format_shortcut(&INDEPENDENT_SCROLL_SHORTCUT)))
                    .clicked()
                {
                    independent_toggled = true;
                }
                if toolbar_toggle(ui, IGNORE_WHITESPACE_TOGGLE_LABEL, ignore_whitespace_on, true, icons::IGNORE_WHITESPACE)
                    .on_hover_text(hint_with_shortcut(IGNORE_WHITESPACE_TOGGLE_HINT, &ui.ctx().format_shortcut(&IGNORE_WHITESPACE_SHORTCUT)))
                    .clicked()
                {
                    ignore_whitespace_toggled = true;
                }
                ui.separator();
                for (command, label, on, enabled, icon) in merge_buttons {
                    let info = command.info();
                    let hint = hint_with_shortcut(&info.label, &ui_commands::shortcut_text(ui.ctx(), &info.shortcuts));
                    let response = toolbar_toggle(ui, &label, on, enabled, icon).on_hover_text(hint);
                    if enabled && response.clicked() {
                        clicked_command = Some(command);
                    }
                }
            });
        });
        if let Some(command) = clicked_command {
            self.run_command(&ui.ctx().clone(), command);
        }
        if toggled {
            self.toggle_void_space();
        }
        if overview_toggled {
            self.toggle_overview_strip();
        }
        if minimap_toggled {
            self.toggle_minimap();
        }
        if independent_toggled {
            self.toggle_independent_scroll();
        }
        if ignore_whitespace_toggled {
            self.toggle_ignore_whitespace();
        }
    }

    /// Changes a view setting from outside the settings dialog: in the saved settings, in those in effect and in an open settings dialog, so its OK doesn't undo it. Saved at once.
    fn change_view(&mut self, change: impl Fn(&mut ViewConfig)) {
        change(&mut self.config.view);
        if let Some(applied) = self.applied_view.as_mut() {
            change(applied);
        }
        if let Some(dialog) = self.settings.as_mut() {
            dialog.change_view(change);
        }
        self.save_config(false);
    }

    /// Shows or hides void space in D, from the toolbar or the Merge menu. Saved at once, and followed by an open settings dialog.
    fn toggle_void_space(&mut self) {
        let on = !self.view().align_output;
        self.change_view(|view| view.align_output = on);
    }

    /// Shows or hides the overview strip, from the toolbar. Saved at once, and followed by an open settings dialog.
    fn toggle_overview_strip(&mut self) {
        let on = !self.view().show_overview_strip;
        self.change_view(|view| view.show_overview_strip = on);
    }

    /// Shows or hides the minimap, from the toolbar, the View menu or Ctrl+M. Saved at once, and followed by an open settings dialog.
    fn toggle_minimap(&mut self) {
        let on = !self.view().show_minimap;
        self.change_view(|view| view.show_minimap = on);
    }

    /// Switches between independent and synced scrolling of the panes, from the toolbar, the View menu or Ctrl+Shift+U. Saved at once, and followed by an open settings dialog.
    fn toggle_independent_scroll(&mut self) {
        let on = !self.view().independent_scroll;
        self.change_view(|view| view.independent_scroll = on);
    }

    /// Turns syntax highlighting on or off from the View menu or command palette. Saved at once, and followed by an open settings dialog.
    fn toggle_syntax_highlighting(&mut self) {
        let on = !self.view().syntax_highlighting;
        self.change_view(|view| view.syntax_highlighting = on);
    }

    /// Turns sticky headers on or off from the View menu or command palette. Saved at once, and followed by an open settings dialog.
    fn toggle_sticky_headers(&mut self) {
        let on = !self.view().show_sticky_headers;
        self.change_view(|view| view.show_sticky_headers = on);
    }

    fn ignores_whitespace(&self) -> bool {
        self.tab.mirror.as_ref().is_some_and(|mirror| mirror.options().ignore_whitespace)
    }


    /// Turns ignoring whitespace in the character diff on or off, from the toolbar, the View menu or Ctrl+Shift+I. The engine recomputes the character diffs; D keeps its choices and edits.
    fn toggle_ignore_whitespace(&mut self) {
        let Some(mirror) = self.tab.mirror.as_ref() else { return };
        let options = kdiff4_protocol::engine::ComparisonOptions {
            ignore_whitespace: !mirror.options().ignore_whitespace,
            ..mirror.options().clone()
        };
        if let Some(dialog) = self.settings.as_mut() {
            dialog.set_ignore_whitespace(options.ignore_whitespace.clone());
        }
        self.send(Command::SetComparisonOptions(options), Pending::ComparisonOptions);
    }


    /// The view settings in effect: the settings dialog's draft while it is open, otherwise the saved ones.
    fn view(&self) -> &ViewConfig {
        self.applied_view.as_ref().unwrap_or(&self.config.view)
    }

    fn pane_options(&self) -> PaneOptions {
        let view = self.view();
        let [r, g, b, a] = view.current_region_color;
        PaneOptions {
            line_numbers: view.show_line_numbers,
            gutters: view.show_gutters,
            current_region_color: egui::Color32::from_rgba_unmultiplied(r, g, b, a),
            jump_context_rows: view.jump_context_lines as usize,
            scroll_step_rows: view.scroll_step_lines as usize,
            drag_scroll_lines_per_second: view.drag_scroll_lines_per_second,
            middle_scroll_lines_per_second: view.middle_scroll_lines_per_second,
            scroll_motion: ScrollMotion {
                smooth: view.smooth_scrolling,
                duration: view.smooth_scroll_ms as f32 / 1000.0,
            },
            region_corner_radius: view.region_corner_radius,
            other_region_border_percent: view.other_region_border_percent,
            whitespace: view.whitespace.clone(),
            overview_strip: view.show_overview_strip,
            minimap: view.show_minimap,
            independent_scroll: view.independent_scroll,
            alignment_color: egui::Color32::from_rgba_unmultiplied(view.alignment_color[0], view.alignment_color[1], view.alignment_color[2], view.alignment_color[3]),
            inset_arrow_gap: view.inset_arrow_gap,
            choosable: self.choosable().len(),
            syntax_highlighting: view.syntax_highlighting,
            sticky_headers: view.show_sticky_headers,
            sticky_header_lines: view.sticky_header_lines,
        }
    }

    fn output_indentation(&self, lines: Lines<'_>) -> Indentation {
        if let Some(indentation) = self.tab.indentation_override {
            return indentation;
        }
        let view = self.view();
        let (style, detected_size) = match view.tab_indentation {
            TabIndentation::Auto => self.tab.detected_indentation.get().unwrap_or_else(|| {
                let detected = editing::detect_indentation(lines);
                self.tab.detected_indentation.set(Some(detected));
                detected
            }),
            style => (style, None),
        };
        Indentation { spaces: style == TabIndentation::Spaces, size: detected_size.unwrap_or(view.tab_size) }
    }


    /// Always one line high, with the message truncated to fit beside the selectors.
    fn show_status(&self, ui: &mut egui::Ui) -> StatusPicks {
        let output = self.tab.mirror.as_ref().and_then(Mirror::output);
        let indentation = output.map(|output| (self.output_indentation(output.lines()), self.tab.indentation_override.is_some()));
        let conflicts = self.tab.mirror.as_ref().and_then(Mirror::conflict_counts);
        let differences = self.tab.mirror.as_ref().and_then(Mirror::difference_counts);
        let job = self.visible_job();
        if job.is_none() && !self.tab.job_started.is_empty() {
            ui.ctx().request_repaint_after(JOB_INDICATOR_DELAY);
        }
        status_bar(
            ui,
            self.tab.status.as_ref(),
            self.messages.unseen_errors(),
            self.tab.language.current(),
            output.map(|output| &output.eol),
            indentation,
            conflicts,
            differences,
            job.as_ref().map(|progress| (progress, self.tab.canceling_job)),
        )
    }


    fn paint_success_blink(&mut self, ctx: &egui::Context) {
        let Some(started_at) = self.success_blink_started_at else { return };
        let settings = self.view().success_blink;
        let duration = f64::from(settings.duration_ms) / 1000.0;
        let elapsed = ctx.input(|input| input.time) - started_at;
        if !settings.enabled || elapsed >= duration {
            self.success_blink_started_at = None;
            return;
        }

        // Apply smoothstep to each half so the tint eases through the peak as well as the endpoints.
        let progress = (elapsed / duration).clamp(0.0, 1.0);
        let phase = 1.0 - (2.0 * progress - 1.0).abs();
        let opacity = phase * phase * (3.0 - 2.0 * phase);
        let [r, g, b] = settings.color;
        let alpha = (f64::from(settings.alpha) * opacity).round() as u8;
        let bounds = ctx.viewport_rect();
        let mut painter = ctx.layer_painter(egui::LayerId::new(egui::Order::Tooltip, egui::Id::unique("success_blink")));
        painter.set_clip_rect(bounds);
        painter.rect_filled(bounds, 0, egui::Color32::from_rgba_unmultiplied(r, g, b, alpha));
        animation::request_frame(ctx);
    }


    /// egui sets the window theme on the first frame, before the window has focus, and Windows then keeps the old title bar colors until focus changes. Sending the theme again once the window has focus repaints the title bar.
    fn refresh_title_bar(&mut self, ctx: &egui::Context) {
        if self.title_bar_refreshed || !ctx.input(|input| input.viewport().focused.unwrap_or(false)) {
            return;
        }
        let theme = dialog_window::title_bar_theme(ctx.options(|options| options.theme_preference));
        ctx.send_viewport_cmd(egui::ViewportCommand::SetTheme(theme));
        self.title_bar_refreshed = true;
    }

    fn update_window_title(&mut self, ctx: &egui::Context) {
        let title = window_title(self.tab.mirror.as_ref());
        if title != self.window_title {
            ctx.send_viewport_cmd(egui::ViewportCommand::Title(title.clone()));
            self.window_title = title;
        }
    }

    fn show_tabs(&mut self, ui: &mut egui::Ui) {
        let sliding = self.tab_order.is_sliding(ui.ctx());
        if sliding {
            animation::request_frame(ui.ctx());
        }
        if !sliding && self.tab.is_blank() && self.background.is_empty() {
            return;
        }
        let enabled = !self.tab_switch_blocked();
        let can_drag = enabled && !sliding && !self.background.is_empty();
        if !can_drag || self.tab_drag.is_some() && ui.input_mut(|input| input.consume_key(Modifiers::NONE, Key::Escape)) {
            self.tab_drag = None;
        }
        let active = self.tab.id;
        let reveal = !sliding && self.tab_drag.is_none() && std::mem::take(&mut self.reveal_tab);
        let mut ids: Vec<_> = self.tab_order.open_ids().collect();
        let mut drag = self.tab_drag;
        let mut dropped = false;
        let mut activate = None;
        let mut close = None;
        let mut selected_rect = None;
        let frame = egui::Frame::side_top_panel(ui.style()).inner_margin(egui::Margin { left: 8, right: 8, top: 4, bottom: 0 });
        let strip = egui::Panel::top("document_tabs").show_separator_line(false).frame(frame).show(ui, |ui| {
            ui.add_enabled_ui(enabled, |ui| {
                ui.spacing_mut().scroll.bar_width = document_tabs::SCROLL_BAR_WIDTH;
                ui.spacing_mut().scroll.floating_width = document_tabs::SCROLL_BAR_FLOATING_WIDTH;
                egui::ScrollArea::horizontal().show(ui, |ui| {
                    ui.horizontal(|ui| {
                        let rects = self.tab_order.allocate(ui);
                        let (pointer, held, released) = ui.input(|input| (input.pointer.latest_pos(), input.pointer.primary_down(), input.pointer.button_released(egui::PointerButton::Primary)));
                        if can_drag && drag.is_none() && held {
                            drag = document_tabs::TabDrag::start(ui, &ids, &rects);
                            activate = drag.map(|drag| drag.id);
                        }
                        let mut floating = None;
                        if let (Some(mut current), Some(pointer)) = (drag, pointer) {
                            if held || released {
                                current.follow(&rects, pointer.x);
                                ids.retain(|&id| id != current.id);
                                ids.insert(current.slot, current.id);
                                drag = Some(current);
                                dropped = released;
                                if !dropped {
                                    document_tabs::TabDrag::scroll(ui, &rects, pointer.x);
                                    floating = Some((current.slot, current.floating_rect(rects[current.slot], pointer.x, ui.clip_rect())));
                                }
                            }
                        }
                        if !held || pointer.is_none() {
                            drag = None;
                        }
                        let mut draw = |slot: usize, floating_rect: Option<egui::Rect>| {
                            let id = ids[slot];
                            let rect = self.tab_order.position(ui, id, slot, &rects, floating_rect);
                            let tab = if id == active { &self.tab } else {
                                self.background.iter().find(|tab| tab.id == id).expect("Tabs: missing background tab")
                            };
                            let path = tab.title_path();
                            let name = path.as_deref().and_then(Path::file_name).map_or("Open".into(), |name| name.to_string_lossy());
                            let label = if tab.is_modified() { format!("● {name}") } else { name.into_owned() };
                            let hint = path.as_deref().map_or("Open files".into(), |path| path.to_string_lossy());
                            let close_enabled = (!self.background.is_empty()).then(|| !tab.is_saving());
                            let selected = drag.map_or(active, |drag| drag.id) == id;
                            if selected {
                                selected_rect = Some((rect, ui.clip_rect()));
                            }
                            let (response, closed) = document_tabs::panel(ui, rect, id, &label, &hint, selected, close_enabled, can_drag, floating_rect.is_some());
                            if reveal && drag.is_none() && id == active {
                                ui.scroll_to_rect(rects[slot], None);
                            }
                            if response.clicked() {
                                activate = Some(id);
                            }
                            if closed {
                                close = Some(id);
                            }
                        };
                        for slot in 0..ids.len() {
                            if floating.is_none_or(|(dragged_slot, _)| dragged_slot != slot) {
                                draw(slot, None);
                            }
                        }
                        if let Some((slot, rect)) = floating {
                            draw(slot, Some(rect));
                        }
                    });
                });
            });
        });
        document_tabs::paint_separator(ui, strip.response.rect, selected_rect);
        let ctx = ui.ctx();
        self.tab_drag = drag;
        if dropped {
            self.tab_order.set_open_order(ids);
        }
        if let Some(id) = close {
            self.close_tab(ctx, id, false);
        } else if let Some(id) = activate {
            self.activate_tab(ctx, id);
        }
    }

    /// Whether a tab without a loaded comparison should show the inline Open form (opening spinner, partial CLI prefill, or an open error) instead of the empty workspace.
    fn shows_tab_form(&self) -> bool {
        self.is_opening() || self.tab.error.is_some() || self.tab.form != OpenForm::default()
    }


    /// Clean empty workspace shown when no comparison is open and no inline form is active. Returns whether Open Files was clicked.
    fn show_empty_workspace(&self, ui: &mut egui::Ui) -> bool {
        let open_shortcut = ui.ctx().format_shortcut(&OPEN_SHORTCUT);
        let settings_shortcut = ui.ctx().format_shortcut(&SETTINGS_SHORTCUT);
        let mut open_clicked = false;
        let top_space = (ui.available_height() * 0.42).max(16.0);
        ui.vertical_centered(|ui| {
            ui.add_space(top_space);
            ui.label(RichText::new("No comparison open").strong());
            ui.add_space(6.0);
            ui.label(RichText::new(format!("Press {open_shortcut} to open files, or {settings_shortcut} to change settings.")).weak());
            ui.add_space(10.0);
            open_clicked = ui.button(EMPTY_WORKSPACE_OPEN_LABEL).clicked();
        });
        open_clicked
    }


    fn show_tab_form(&mut self, ui: &mut egui::Ui) -> Option<FormAction> {
        if self.is_opening() {
            let mut cancel_clicked = false;
            ui.horizontal(|ui| {
                if let Some(progress) = self.tab.active_job.as_ref().filter(|job| job.total > 0) {
                    let fraction = (progress.done as f32 / progress.total as f32).clamp(0.0, 1.0);
                    ui.add(egui::ProgressBar::new(fraction).desired_width(140.0));
                } else {
                    ui.spinner();
                }
                ui.label(if self.tab.canceling_job { "Canceling…" } else { "Opening files…" });
                if ui.add_enabled(!self.tab.canceling_job, egui::Button::new("Cancel")).clicked() {
                    cancel_clicked = true;
                }
            });
            if cancel_clicked || ui.ctx().input_mut(|input| input.consume_key(Modifiers::NONE, Key::Escape)) {
                self.cancel_active_job();
            }
            None
        } else {
            self.tab.form.show(ui, Some(self.tab.id), self.tab.error.as_deref(), false)
        }
    }

    /// Keeps the native frame's corners in step with the configured radius.
    fn update_window_frame(&mut self, frame: &eframe::Frame) {
        let radius = self.applied_view.as_ref().map(|view| view.corner_radius).unwrap_or(config::DEFAULT_CORNER_RADIUS);
        if self.frame_radius != Some(radius) {
            window_frame::apply(frame, window_frame::corner_preference(radius));
            self.frame_radius = Some(radius);
        }
    }

    fn handle_tab_shortcuts(&mut self, ctx: &egui::Context) {
        if self.tab_switch_blocked() || self.tab_drag.is_some() {
            return;
        }
        let consume = |shortcut: &KeyboardShortcut| ctx.input_mut(|input| {
            let count = input.events.len();
            input.events.retain(|event| !matches!(event,
                egui::Event::Key { key, pressed: true, modifiers, .. }
                    if *key == shortcut.logical_key && modifiers.matches_exact(shortcut.modifiers)
            ));
            input.events.len() != count
        });
        if consume(&MOVE_TAB_LEFT_SHORTCUT) {
            self.move_active_tab(ctx, false);
        } else if consume(&MOVE_TAB_RIGHT_SHORTCUT) {
            self.move_active_tab(ctx, true);
        } else if consume(&PREVIOUS_TAB_SHORTCUT) || consume(&LEFT_TAB_SHORTCUT) {
            self.switch_tab(ctx, false);
        } else if consume(&NEXT_TAB_SHORTCUT) || consume(&RIGHT_TAB_SHORTCUT) {
            self.switch_tab(ctx, true);
        } else if consume(&SWITCH_SOURCE_HEADER_SHORTCUT) {
            // On macOS, Option+O also queues a Text event ("ø"); drop it so switching or noop never types into D or a focused field.
            ctx.input_mut(|input| input.events.retain(|event| !matches!(event, egui::Event::Text(_))));
            self.switch_source_header(ctx);
        }
        if consume(&REOPEN_TAB_SHORTCUT) {
            self.reopen_tab(ctx);
        } else if consume(&OPEN_TAB_SHORTCUT) {
            self.open_form();
        } else if consume(&CLOSE_TAB_SHORTCUT) || consume(&CLOSE_TAB_ALT_SHORTCUT) {
            self.close_tab(ctx, self.tab.id, false);
        }
    }
}


/// How far egui scrolls for a line of the mouse wheel, in the frames that start from now on.
fn set_line_scroll_speed(ctx: &egui::Context, speed: f32) {
    ctx.options_mut(|options| options.input_options.line_scroll_speed = speed);
}


impl eframe::App for KdiffApp {
    /// egui spreads a wheel notch over a tenth of a second of frames drawn one right after another. The panes scroll by the notch themselves, so for them egui gets nothing to spread.
    fn raw_input_hook(&mut self, ctx: &egui::Context, raw_input: &mut egui::RawInput) {
        let taken = raw_input.viewport_id == egui::ViewportId::ROOT && self.tab.mirror.is_some() && panes::takes_wheel_notches(ctx, &self.tab.panes, raw_input);
        set_line_scroll_speed(ctx, if taken { 0.0 } else { egui::InputOptions::default().line_scroll_speed });
    }

    fn logic(&mut self, ctx: &egui::Context, frame: &mut eframe::Frame) {
        // Dialog windows read their input during this frame, without the hook above.
        set_line_scroll_speed(ctx, egui::InputOptions::default().line_scroll_speed);
        self.drain_messages(ctx, true);
        let mut background = std::mem::take(&mut self.background);
        for tab in &mut background {
            std::mem::swap(&mut self.tab, tab);
            self.drain_messages(ctx, false);
            std::mem::swap(&mut self.tab, tab);
        }
        self.background = background;
        let closing = ctx.input(|input| input.viewport().close_requested());
        if !closing && !self.exiting {
            self.receive_launches(ctx, false);
            self.close_canceled_tabs(ctx);
        }
        self.update_window_state(ctx, frame);
        if closing {
            self.exit(ctx, false);
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame) {
        if self.exiting {
            return;
        }
        let ctx = ui.ctx().clone();
        self.keep_tab_in_output(&ctx);
        self.handle_tab_shortcuts(&ctx);
        self.show_menu(ui);
        if self.exiting {
            return;
        }
        if std::mem::take(&mut self.close_tab_requested) {
            self.close_tab(&ctx, self.tab.id, false);
        }
        if self.tab.mirror.is_some() {
            self.show_toolbar(ui);
        }
        self.show_tabs(ui);
        if self.close_confirmation.is_none() && self.open_dialog.is_none() && self.updater.update_window.is_none() && self.tab.eol_prompt.is_none() {
            self.handle_shortcuts(&ctx);
        }
        if self.exiting {
            return;
        }
        self.handle_pane_keys(&ctx);
        self.unfold_around_caret();
        self.request_document_analysis();
        self.refresh_find();
        let aligned = self.view().align_output;
        if let Some(mirror) = self.tab.mirror.as_mut() {
            mirror.set_aligned(aligned);
        }
        let pane_options = self.pane_options();

        let mut form_action = None;
        let mut open_requested = false;
        let mut pane_actions = Vec::new();
        let mut find_events = Vec::new();
        let mut go_to_line_event = None;
        let mut eol_pick = None;
        let mut show_messages = false;
        let mut cancel_job = false;
        let palette_top = ui.available_rect_before_wrap().center_top() + egui::vec2(0.0, FIND_BAR_MARGIN.y);
        match self.tab.mirror.as_ref() {
            None => {
                egui::CentralPanel::default().show(ui, |ui| {
                    if self.shows_tab_form() {
                        form_action = self.show_tab_form(ui);
                    } else {
                        open_requested = self.show_empty_workspace(ui);
                    }
                });
            }
            Some(mirror) => {
                let picks = self.show_status(ui);
                if let Some(picked) = picks.language {
                    self.tab.language.pick(picked, mirror);
                }
                eol_pick = picks.eol;
                show_messages = picks.messages;
                cancel_job = picks.cancel_job;
                if let Some(indentation) = picks.indentation {
                    self.tab.indentation_override = indentation;
                }
                let find_corner = ui.available_rect_before_wrap().right_top() + egui::vec2(-FIND_BAR_MARGIN.x, FIND_BAR_MARGIN.y);
                pane_actions = ui.push_id(("document", self.tab.id), |ui| {
                    panes::show_session(ui, mirror, &mut self.tab.panes, &pane_options)
                }).inner;
                self.tab.panes.reveal_caret = false;
                if self.tab.panes.find.open {
                    find_events = find::show_bar(&ctx, self.tab.id, find_corner, &mut self.tab.panes.find);
                }
                if self.tab.panes.go_to_line.open {
                    let corner = if self.tab.panes.find.open { find_corner + egui::vec2(0.0, self.tab.panes.find.height + FIND_BAR_GAP) } else { find_corner };
                    let line_count = self.go_to_line_count();
                    go_to_line_event = go_to_line::show_bar(&ctx, self.tab.id, corner, &mut self.tab.panes.go_to_line, line_count);
                }
            }
        }
        for action in pane_actions {
            self.handle_pane_action(&ctx, action);
        }
        for event in find_events {
            self.handle_find_event(&ctx, event);
        }
        if let Some(event) = go_to_line_event {
            self.handle_go_to_line_event(&ctx, event);
        }
        if cancel_job {
            self.cancel_active_job();
        }
        if show_messages {
            self.run_command(&ctx, UiCommand::Messages);
        }
        if let Some(action) = form_action {
            self.handle_form_action(action);
        }
        if open_requested {
            self.open_form();
        }
        if let Some(style) = eol_pick {
            self.send(Command::SetOutputEol(style), Pending::SetOutputEol);
        }
        self.show_palette(&ctx, palette_top);
        self.show_open_dialog(&ctx);
        self.show_inset_prompt(&ctx);
        self.show_eol_prompt(&ctx);
        self.show_heuristics(&ctx);
        self.show_settings(&ctx);
        self.show_shortcuts(&ctx);
        self.show_messages(&ctx);
        self.show_update_window(&ctx);
        self.show_close_confirmation(&ctx);
        self.dialogs.end_frame(frame.window_handle().ok().map(|handle| handle.as_raw()));
        self.update_window_frame(frame);
        self.refresh_title_bar(&ctx);
        self.update_window_title(&ctx);
        self.paint_success_blink(&ctx);
        self.paint_conflict_popup(&ctx);
    }
}

/// The caret at the start of `region` in `document`, with its void row when the region shows no line there.
fn region_start_caret(mirror: &Mirror, document: Document, region: usize) -> Option<(Cursor, Option<usize>)> {
    let lines = lines_of(mirror, document.clone())?;
    let rows = rows_of(mirror, document)?;
    let (position, void_row) = rows.caret_at_row(rows.region_start(region)?, 0, text_end(lines));
    Some((Cursor::at(editing::clamp(lines, position)), void_row))
}

fn rows_of(mirror: &Mirror, document: Document) -> Option<Rows<'_>> {
    match document {
        Document::D => mirror.output().map(|_| Rows::Mapped(mirror.output_rows())),
        document => {
            let text = mirror.document(document.clone())?;
            Some(mirror.rows(document).map_or(Rows::PerLine(text.line_count()), Rows::Mapped))
        }
    }
}

fn surrender_focus(ctx: &egui::Context) {
    ctx.memory_mut(|memory| {
        if let Some(focused) = memory.focused() {
            memory.surrender_focus(focused);
        }
    });
}


fn text_end(lines: Lines<'_>) -> Position {
    editing::move_caret(lines, Position::default(), Motion::DocumentEnd)
}

/// Moves the caret. Up, Down, PageUp and PageDown go row by row, so the caret can stop on void rows; other motions work on lines and leave voids.
fn move_by_rows(lines: Lines<'_>, rows: Rows<'_>, caret: Caret, motion: Motion, extend: bool) -> (Cursor, Option<usize>) {
    let delta = match motion {
        Motion::Up => -1,
        Motion::Down => 1,
        Motion::PageUp(page) => -(page as isize),
        Motion::PageDown(page) => page as isize,
        _ => return (editing::move_cursor(lines, caret.cursor, motion, extend), None),
    };
    if rows.len() == 0 {
        return (editing::move_cursor(lines, caret.cursor, motion, extend), None);
    }
    let target = rows::step_row(text_view::caret_row(rows, caret), delta, rows.len());
    let (position, void_row) = rows.caret_at_row(target, caret.cursor.head.column, text_end(lines));
    let head = editing::clamp(lines, position);
    let cursor = if extend {
        Cursor {
            anchor: caret.cursor.anchor,
            head,
        }
    } else {
        Cursor::at(head)
    };
    (cursor, void_row)
}

fn navigation_noun(to: Navigation) -> &'static str {
    match to {
        Navigation::PreviousDifference => "previous difference",
        Navigation::NextDifference => "next difference",
        Navigation::PreviousConflict => "previous conflict",
        Navigation::NextConflict => "next conflict",
    }
}

/// Whether a UI command can run now, the reason a menu gives while it can't, and whether a toggle is on.
struct CommandState {
    enabled: bool,
    checked: Option<bool>,
    disabled_hint: Option<&'static str>,
}


/// What the user picked in the status bar this frame.
#[derive(Default)]
struct StatusPicks {
    language: Option<Language>,
    eol: Option<EolStyle>,
    indentation: Option<Option<Indentation>>,
    /// The message or the count of unseen errors was clicked.
    messages: bool,
    /// The Cancel button of the active host job indicator was clicked.
    cancel_job: bool,
}


fn command_job_kind(command: &Command) -> Option<JobKind> {
    match command {
        Command::Open(_) => Some(JobKind::Open),
        Command::LoadSource { .. } | Command::Reload { .. } => Some(JobKind::Reload),
        Command::SetComparisonOptions(_) | Command::ApplyAlignments { .. } | Command::ApplyHeuristicAlignments { .. } => Some(JobKind::Compare),
        Command::ProposeHeuristicAlignments { .. } => Some(JobKind::Heuristics),
        Command::ResolveConflictWithAi { .. } | Command::ResolveAllConflictsWithAi { .. } => Some(JobKind::AiResolve),
        Command::FindFoldRanges { .. } => Some(JobKind::FoldRanges),
        Command::FindSyntaxHighlights { .. } => Some(JobKind::SyntaxHighlights),
        Command::FindScopes { .. } => Some(JobKind::Scopes),
        _ => None,
    }
}


fn job_label(kind: JobKind, canceling: bool) -> &'static str {
    if canceling {
        return "Canceling…";
    }
    match kind {
        JobKind::Open => "Opening…",
        JobKind::Reload => "Reloading…",
        JobKind::Compare => "Comparing…",
        JobKind::Heuristics => "Analyzing…",
        JobKind::FoldRanges => "Finding folds…",
        JobKind::SyntaxHighlights => "Highlighting…",
        JobKind::Scopes => "Finding scopes…",
        JobKind::AiResolve => "Resolving with AI…",
    }
}


fn ai_indicator_color(state: &AiState, dark: bool) -> egui::Color32 {
    match (state, dark) {
        (AiState::Unloaded, false) => egui::Color32::from_rgb(0xD9, 0x38, 0x38),
        (AiState::Unloaded, true) => egui::Color32::from_rgb(0xEF, 0x53, 0x50),
        (AiState::Loading { .. }, false) => egui::Color32::from_rgb(0xE6, 0x8A, 0x00),
        (AiState::Loading { .. }, true) => egui::Color32::from_rgb(0xFF, 0xA7, 0x26),
        (AiState::Loaded { .. }, false) => egui::Color32::from_rgb(0x2E, 0x9E, 0x47),
        (AiState::Loaded { .. }, true) => egui::Color32::from_rgb(0x4C, 0xAF, 0x50),
    }
}


/// What is being loaded and how far it is, or `None` if nothing is.
fn ai_loading_text(state: &AiState) -> Option<String> {
    let AiState::Loading { model, phase, done, total } = state else { return None };
    if *total == 0 {
        return Some(format!("{phase} ({})", model.short_label()));
    }
    let percent = (*done as f64 * 100.0 / *total as f64).clamp(0.0, 100.0);
    Some(format!("{phase} ({percent:.0}%, {})", model.short_label()))
}


fn ai_status_tooltip(model: AiModel, status: &AiStatus) -> String {
    match &status.state {
        AiState::Unloaded => match status.error.as_deref() {
            Some(error) => format!("Local AI is off ({error}). Click to retry loading {}. Right-click to switch model.", model.display_name()),
            None => format!("Local AI is off. Click to load {} into VRAM. Right-click to switch model.", model.display_name()),
        },
        AiState::Loading { .. } => format!("{} — click to cancel", ai_loading_text(&status.state).unwrap_or_default()),
        AiState::Loaded { model: loaded, device } => {
            let place = match device {
                Some(AiDevice::Gpu) => " in VRAM".to_string(),
                Some(AiDevice::Split { gpu_layers, total_layers }) => format!(", but only {gpu_layers} of its {total_layers} layers fit into VRAM, so it is slower"),
                Some(AiDevice::Cpu) => " on the CPU, which is slow: no usable GPU was found".to_string(),
                None => String::new(),
            };
            format!("{} is loaded{place}. Click to unload. Right-click to switch model.", loaded.display_name())
        }
    }
}


/// Draws the top-right menu-bar AI toggle button with its tri-state circular indicator (red/orange/green) and right-click 7B/14B switcher.
fn show_ai_toggle_button(ui: &mut egui::Ui, model: AiModel, status: &AiStatus) -> (bool, Option<AiModel>) {
    let displayed = match &status.state {
        AiState::Loading { model, .. } | AiState::Loaded { model, .. } => *model,
        AiState::Unloaded => model,
    };
    let label = displayed.display_name().to_string();
    let font_id = egui::TextStyle::Button.resolve(ui.style());
    let galley = ui.painter().layout_no_wrap(label, font_id, ui.visuals().text_color());
    let dot_diameter = 8.0;
    let gap = 5.0;
    let padding = egui::vec2(7.0, 2.0);
    let size = egui::vec2(padding.x * 2.0 + dot_diameter + gap + galley.size().x, (galley.size().y + padding.y * 2.0).max(18.0));
    let (rect, response) = ui.allocate_exact_size(size, egui::Sense::click());
    if ui.is_rect_visible(rect) {
        let visuals = ui.style().interact(&response);
        let fill = if response.hovered() || response.is_pointer_button_down_on() {
            visuals.bg_fill
        } else {
            egui::Color32::TRANSPARENT
        };
        let stroke = if response.hovered() {
            visuals.bg_stroke
        } else {
            egui::Stroke::NONE
        };
        ui.painter().rect(rect, visuals.corner_radius, fill, stroke, egui::StrokeKind::Inside);
        let dot_center = egui::pos2(rect.left() + padding.x + dot_diameter / 2.0, rect.center().y);
        let dot_color = ai_indicator_color(&status.state, ui.visuals().dark_mode);
        ui.painter().circle_filled(dot_center, dot_diameter / 2.0, dot_color);
        ui.painter().circle_stroke(dot_center, dot_diameter / 2.0, egui::Stroke::new(0.75, ui.visuals().text_color().gamma_multiply(0.35)));
        let text_pos = egui::pos2(rect.left() + padding.x + dot_diameter + gap, rect.center().y - galley.size().y / 2.0);
        ui.painter().galley(text_pos, galley, visuals.text_color());
    }
    let state_name = match &status.state {
        AiState::Unloaded => "off",
        AiState::Loading { .. } => "loading",
        AiState::Loaded { .. } => "loaded",
    };
    response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, format!("{}: {state_name}", displayed.display_name())));
    let mut picked = None;
    response.context_menu(|ui| {
        ui.label(RichText::new("Local AI model").strong());
        ui.separator();
        for option in AiModel::ALL {
            let text = if option == AiModel::default() {
                format!("{} (default)", option.display_name())
            } else {
                option.display_name().to_string()
            };
            if ui.selectable_label(model == option, text).clicked() {
                picked = Some(option);
                ui.close();
            }
        }
    });
    let clicked = response.on_hover_text(ai_status_tooltip(model, status)).clicked();
    (clicked, picked)
}


/// The message at the left, after the count of errors not yet seen in the Messages window, and the Bottom Controls at the right. A click on the message or the count asks for the Messages window.
fn status_bar(
    ui: &mut egui::Ui,
    status: Option<&Status>,
    unseen_errors: usize,
    language: &Language,
    eol: Option<&EolChoice>,
    indentation: Option<(Indentation, bool)>,
    conflicts: Option<ConflictCounts>,
    differences: Option<DifferenceCounts>,
    job: Option<(&JobProgress, bool)>,
) -> StatusPicks {
    let mut picks = StatusPicks::default();
    egui::Panel::bottom("status_bar").show(ui, |ui| {
        let (text, color) = match status {
            Some(status) if status.is_error => (status.text.as_str(), ui.visuals().error_fg_color),
            Some(status) => (status.text.as_str(), theme::palette_of(ui).weak_text),
            None => ("Ready", theme::palette_of(ui).weak_text),
        };
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            picks.language = language::show_selector(ui, language);
            if let Some(eol) = eol {
                picks.eol = eol::show_selector(ui, eol);
            }
            if let Some((current, overridden)) = indentation {
                picks.indentation = indentation_selector(ui, current, overridden);
            }
            if let Some(conflicts) = conflicts {
                conflict_label(ui, conflicts);
            }
            if let Some(differences) = differences {
                difference_label(ui, differences);
            }
            ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                if let Some((progress, canceling)) = job {
                    ui.label(RichText::new(job_label(progress.job, canceling)).color(theme::palette_of(ui).weak_text));
                    if progress.total > 0 {
                        let fraction = (progress.done as f32 / progress.total as f32).clamp(0.0, 1.0);
                        ui.add(egui::ProgressBar::new(fraction).desired_width(96.0).desired_height(12.0));
                    } else {
                        ui.spinner();
                    }
                    if ui.add_enabled(!canceling, egui::Button::new("Cancel").small()).clicked() {
                        picks.cancel_job = true;
                    }
                } else {
                    if let Some(badge) = messages::error_badge(unseen_errors) {
                        let badge = egui::Label::new(RichText::new(badge).color(ui.visuals().error_fg_color).strong()).sense(egui::Sense::click());
                        picks.messages |= ui.add(badge).on_hover_text(UNSEEN_ERRORS_HINT).clicked();
                    }
                    let message = egui::Label::new(RichText::new(text).color(color)).truncate().sense(egui::Sense::click());
                    picks.messages |= ui.add(message).on_hover_text(MESSAGES_HINT).clicked();
                }
            });
        });
    });
    picks
}

fn indentation_selector(ui: &mut egui::Ui, current: Indentation, overridden: bool) -> Option<Option<Indentation>> {
    let kind = match (current.spaces, current.size) {
        (true, 1) => "space",
        (true, _) => "spaces",
        (false, 1) => "tab",
        (false, _) => "tabs",
    };
    let mut updated = current.clone();
    let mut restore = false;
    let popup = SwitchPopup { title: None, close_behavior: egui::PopupCloseBehavior::CloseOnClickOutside, max_height: None };
    bottom_switch(ui, "Change indentation for this merge output", format!("{} {kind}", current.size).into(), ["4 spaces"], None, popup, |ui| {
        ui.selectable_value(&mut updated.spaces, false, "Tabs");
        ui.selectable_value(&mut updated.spaces, true, "Spaces");
        ui.horizontal(|ui| {
            let label = ui.label("Tab size");
            ui.add(egui::DragValue::new(&mut updated.size).range(1..=config::MAX_TAB_SIZE)).labelled_by(label.id);
        });
        ui.separator();
        restore = ui.add_enabled(overridden, egui::Button::new("Restore defaults")).clicked();
        if restore {
            ui.close();
        }
    });
    if restore {
        Some(None)
    } else {
        (updated != current).then_some(Some(updated))
    }
}


/// Room for the icon and label side by side, plus the button padding.
fn toolbar_button_size(label_size: egui::Vec2, padding: egui::Vec2) -> egui::Vec2 {
    egui::vec2(TOOLBAR_ICON_SIZE + TOOLBAR_ICON_GAP + label_size.x, label_size.y.max(TOOLBAR_ICON_SIZE)) + padding * 2.0
}

/// A bordered toolbar button with its icon to the left of the label.
fn toolbar_toggle(ui: &mut egui::Ui, label: &str, on: bool, enabled: bool, image: Icon) -> egui::Response {
    let palette = theme::palette_of(ui);
    let color = if enabled { palette.text } else { palette.weak_text.gamma_multiply(0.5) };
    let galley = ui.painter().layout_no_wrap(label.to_string(), egui::TextStyle::Button.resolve(ui.style()), color);
    let padding = ui.spacing().button_padding;
    let (rect, response) = ui.allocate_exact_size(toolbar_button_size(galley.size(), padding), egui::Sense::click());
    response.widget_info(|| egui::WidgetInfo::selected(egui::Role::Button, enabled, on, label));
    let fill = if on {
        ui.visuals().selection.bg_fill
    } else {
        theme::ui_accent(palette.window_bg)
    };
    let outline = if enabled && (response.hovered() || response.has_focus()) { palette.text } else { palette.pane_border };
    ui.painter().rect(
        rect,
        theme::corner_radius_of(ui),
        fill,
        egui::Stroke::new(1.0, outline),
        egui::StrokeKind::Inside,
    );
    let icon = egui::Rect::from_center_size(
        egui::pos2(rect.left() + padding.x + TOOLBAR_ICON_SIZE / 2.0, rect.center().y),
        egui::vec2(TOOLBAR_ICON_SIZE, TOOLBAR_ICON_SIZE),
    );
    image.image().tint(color).paint_at(ui, icon);
    ui.painter()
        .galley(egui::pos2(icon.right() + TOOLBAR_ICON_GAP, rect.center().y - galley.size().y / 2.0), galley, color);
    response
}


/// The number of the applied alignment around `line` of `document` that is innermost: the one with the shortest part there, and of equal parts the one nested in the most alignments.
fn innermost_applied_alignment(alignments: &Alignments, document: Document, line: usize, documents: usize) -> Option<u32> {
    let mut numbers: Vec<u32> = alignments.marks.iter().filter(|mark| mark.status == MarkStatus::Applied).map(|mark| mark.number).collect();
    numbers.sort_unstable();
    numbers.dedup();
    let complete: Vec<(u32, Vec<std::ops::Range<usize>>)> = numbers
        .into_iter()
        .filter_map(|number| {
            let parts = Document::ALL
                .iter()
                .take(documents)
                .map(|document| alignments.of(document.clone()).find(|mark| mark.number == number && mark.status == MarkStatus::Applied).map(|mark| mark.lines.clone()))
                .collect::<Option<Vec<_>>>()?;
            Some((number, parts))
        })
        .collect();
    let index = Document::ALL.iter().position(|candidate| *candidate == document)?;
    let holds = |parts: &Vec<std::ops::Range<usize>>| parts.get(index).is_some_and(|part| part.start <= line && line < part.end);
    let depth = |parts: &Vec<std::ops::Range<usize>>| complete.iter().filter(|(_, other)| other != parts && other.iter().zip(parts.iter()).all(|(other, part)| other.start <= part.start && part.end <= other.end)).count();
    complete
        .iter()
        .filter(|(_, parts)| holds(parts))
        .min_by_key(|(_, parts)| (parts[index].len(), std::cmp::Reverse(depth(parts))))
        .map(|(number, _)| number.clone())
}


/// `lines` with the lines of the fold their last line is the header of, so marking a folded entity's header row marks all of it.
fn through_folds(folds: &Folds, lines: std::ops::Range<usize>) -> std::ops::Range<usize> {
    let last = lines.end.saturating_sub(1);
    match folds.folded().iter().find(|fold| fold.start == last) {
        Some(fold) => lines.start..lines.end.max(fold.end.clone()),
        None => lines,
    }
}


fn replaced_summary(count: usize) -> String {
    match count {
        0 => "Nothing to replace".to_string(),
        1 => "Replaced 1 match".to_string(),
        count => format!("Replaced {count} matches"),
    }
}


fn lines_of(mirror: &Mirror, document: Document) -> Option<Lines<'_>> {
    match document {
        Document::D => mirror.output().map(|output| output.lines()),
        document => mirror.document(document).map(|text| Lines {
            text: &text.text,
            ranges: &text.lines,
        }),
    }
}

/// Caret keys; with Ctrl, Left and Right jump by words, and Home and End go to the start and end of the document.
fn motion_for(key: Key, modifiers: Modifiers, page_rows: usize) -> Option<Motion> {
    let motion = match key {
        Key::ArrowLeft if modifiers.command => Motion::WordLeft,
        Key::ArrowRight if modifiers.command => Motion::WordRight,
        Key::ArrowLeft => Motion::Left,
        Key::ArrowRight => Motion::Right,
        Key::ArrowUp => Motion::Up,
        Key::ArrowDown => Motion::Down,
        Key::Home if modifiers.command => Motion::DocumentStart,
        Key::End if modifiers.command => Motion::DocumentEnd,
        Key::Home => Motion::LineStart,
        Key::End => Motion::LineEnd,
        Key::PageUp => Motion::PageUp(page_rows),
        Key::PageDown => Motion::PageDown(page_rows),
        _ => return None,
    };
    Some(motion)
}

/// Whether `key` with the caret at `cursor` would join, split, add or remove lines, or edit around a void, which the strip's fixed row must not allow.
fn changes_line_structure(lines: Lines<'_>, cursor: Cursor, on_void: bool, key: &EditKey) -> bool {
    let (start, end) = cursor.range();
    if start.line != end.line {
        return true;
    }
    match key {
        EditKey::Insert(text) => text.contains(['\n', '\r']),
        _ if on_void => true,
        EditKey::Newline => true,
        EditKey::Backspace | EditKey::DeleteWordLeft => !cursor.has_selection() && cursor.head.column == 0,
        EditKey::Delete | EditKey::DeleteWordRight => !cursor.has_selection() && cursor.head.column >= lines.line_chars(cursor.head.line),
    }
}

/// Whether `event` is Tab or Shift+Tab, with whether Shift is held; `None` for other events and modifiers.
fn tab_key(event: &egui::Event) -> Option<bool> {
    match event {
        egui::Event::Key { key: Key::Tab, pressed: true, modifiers, .. } if modifiers.is_none() => Some(false),
        egui::Event::Key { key: Key::Tab, pressed: true, modifiers, .. } if *modifiers == Modifiers::SHIFT => Some(true),
        _ => None,
    }
}


/// Enter works with Ctrl held too, so a fast Ctrl+V, Enter sequence loses no line breaks. Ctrl+Backspace and Ctrl+Delete delete by words.
fn edit_key_for(key: Key, modifiers: Modifiers) -> Option<EditKey> {
    if modifiers.alt {
        return None;
    }
    match key {
        Key::Enter => Some(EditKey::Newline),
        Key::Backspace if modifiers.command => Some(EditKey::DeleteWordLeft),
        Key::Delete if modifiers.command => Some(EditKey::DeleteWordRight),
        Key::Backspace => Some(EditKey::Backspace),
        Key::Delete => Some(EditKey::Delete),
        _ => None,
    }
}

/// A's file name followed by the app name, or only the app name when no files are open.
fn window_title(mirror: Option<&Mirror>) -> String {
    let name = mirror
        .and_then(|mirror| mirror.document(Document::A))
        .and_then(|text| text.path.file_name())
        .map(|name| name.to_string_lossy().into_owned())
        .filter(|name| !name.is_empty());
    match name {
        Some(name) => format!("{name} - {WINDOW_TITLE}"),
        None => WINDOW_TITLE.to_string(),
    }
}


#[cfg(test)]
mod tests {
    use crate::about_dialog;
    use super::*;

    /// A 2-way merge of two lines: a modified region resolved to B, then an unchanged one; D is "b\nx\n".
    fn resolved_snapshot() -> kdiff4_protocol::Snapshot {
        use kdiff4_protocol::engine::{Comparison, ComparisonOptions, EngineCapabilities, HunkChange, Region, RegionStatus, Row};
        use kdiff4_protocol::{Choice, DocumentText, EolStyle, OutputDocument, RegionMerge, Revision, Snapshot};
        use std::path::PathBuf;
        let source = |document: Document, text: &str| DocumentText {
            document: document.clone(),
            path: PathBuf::from(format!("{}.txt", document.letter())),
            label: None,
            eol: Some(EolStyle::Lf),
            text: text.to_string(),
            lines: vec![0..1, 2..3],
            allow_missing: false,
        };
        let region = |index: usize, status: RegionStatus| Region {
            hunks: vec![index..index + 1, index..index + 1],
            status,
            rows: vec![Row {
                lines: vec![Some(index), Some(index)],
            }],
        };
        let comparison = Comparison {
            regions: vec![region(0, RegionStatus::Diff(HunkChange::Modified)), region(1, RegionStatus::Diff(HunkChange::Unchanged))],
        };
        let merge = vec![
            RegionMerge {
                choice: Choice::Hunks(vec![Document::B]),
                edited: false,
                ai_resolved: false,
                output_lines: 1,
            },
            RegionMerge {
                choice: Choice::Hunks(vec![Document::A]),
                edited: false,
                ai_resolved: false,
                output_lines: 1,
            },
        ];
        let output = OutputDocument {
            path: None,
            text: "b\nx\n".to_string(),
            modified: false,
            eol: EolChoice::default(),
        };
        Snapshot {
            revision: Revision(1),
            documents: vec![source(Document::A, "a\nx\n"), source(Document::B, "b\nx\n")],
            output: Some(output),
            comparison,
            engine: EngineCapabilities::default(),
            merge,
            options: ComparisonOptions::default(),
            current_region: None,
            char_diffs: Vec::new(),
            alignments: kdiff4_protocol::Alignments::default(),
        }
    }


    fn resolved_mirror() -> Mirror {
        Mirror::from_snapshot(resolved_snapshot(), false)
    }


    #[test]
    fn window_title_is_app_name_without_files() {
        assert_eq!(window_title(None), "Kdiff4");
    }


    #[test]
    fn window_title_shows_a_file_name() {
        assert_eq!(window_title(Some(&resolved_mirror())), "A.txt - Kdiff4");
    }


    /// An app showing `resolved_mirror()` over an in-process transport, with the host end of it. The user's saved settings are not used.
    fn app_with_session() -> (KdiffApp, kdiff4_protocol::HostEndpoint, egui::Context) {
        let (client, host) = kdiff4_protocol::in_process();
        let ctx = egui::Context::default();
        let mut app = KdiffApp::new(&ctx, client, || Ok(kdiff4_protocol::in_process().0));
        app.config = GuiConfig::default();
        app.tab.mirror = Some(resolved_mirror());
        (app, host, ctx)
    }


    impl KdiffApp {
        fn tab_ids(&self) -> Vec<usize> {
            self.tab_order.open_ids().collect()
        }
    }


    #[test]
    fn tab_shortcuts_switch_close_and_reopen_in_place() {
        let (mut app, _host, ctx) = app_with_session();
        assert!(app.activate_new_tab(&ctx));
        assert!(app.activate_new_tab(&ctx));
        press(&mut app, &ctx, Key::ArrowLeft, Modifiers::ALT);
        assert_eq!(app.tab.id, 1);
        press(&mut app, &ctx, Key::ArrowRight, Modifiers::ALT);
        assert_eq!(app.tab.id, 2);
        // With the default no-cycling setting, Alt+Right stops at the last tab.
        press(&mut app, &ctx, Key::ArrowRight, Modifiers::ALT);
        assert_eq!(app.tab.id, 2);
        press(&mut app, &ctx, Key::ArrowLeft, Modifiers::ALT);
        press(&mut app, &ctx, Key::ArrowLeft, Modifiers::ALT);
        assert_eq!(app.tab.id, 0);
        press(&mut app, &ctx, Key::ArrowLeft, Modifiers::ALT);
        assert_eq!(app.tab.id, 0);

        press(&mut app, &ctx, Key::T, Modifiers::COMMAND.plus(Modifiers::SHIFT));
        assert_eq!(app.tab_ids(), [0, 1, 2]);
        press(&mut app, &ctx, Key::W, Modifiers::COMMAND);
        assert_eq!(app.tab_ids(), [1, 2]);
        press(&mut app, &ctx, Key::W, Modifiers::COMMAND);
        assert_eq!(app.tab_ids(), [2]);

        press(&mut app, &ctx, Key::W, Modifiers::COMMAND.plus(Modifiers::SHIFT));
        assert_eq!(app.tab_ids(), [2]);
        press(&mut app, &ctx, Key::T, Modifiers::COMMAND.plus(Modifiers::SHIFT));
        assert_eq!(app.tab.id, 1);
        assert_eq!(app.tab_ids(), [1, 2]);
        let (client, host) = kdiff4_protocol::in_process();
        let client = std::cell::RefCell::new(Some(client));
        app.new_client = Box::new(move || Ok(client.borrow_mut().take().unwrap()));
        press(&mut app, &ctx, Key::T, Modifiers::COMMAND.plus(Modifiers::SHIFT));
        assert_eq!(app.tab.id, 0);
        assert_eq!(app.tab_ids(), [0, 1, 2]);
        let files = OpenFiles { a: "A.txt".into(), b: "B.txt".into(), ..OpenFiles::default() };
        assert_eq!(sent(app, host), [Command::Open(files)]);
    }


    #[test]
    fn tab_switching_stops_at_ends_by_default_and_wraps_when_allowed() {
        let (mut app, _host, ctx) = app_with_session();
        assert!(app.activate_new_tab(&ctx));
        assert!(app.activate_new_tab(&ctx));
        assert_eq!(app.tab_ids(), [0, 1, 2]);
        assert_eq!(app.tab.id, 2);
        assert!(app.view().stop_at_tab_ends);

        // Both Alt+Right and Ctrl+Tab stop at the last tab by default.
        press(&mut app, &ctx, Key::ArrowRight, Modifiers::ALT);
        assert_eq!(app.tab.id, 2);
        press(&mut app, &ctx, Key::Tab, Modifiers::CTRL);
        assert_eq!(app.tab.id, 2);

        app.activate_tab(&ctx, 0);
        // Both Alt+Left and Ctrl+Shift+Tab stop at the first tab by default.
        press(&mut app, &ctx, Key::ArrowLeft, Modifiers::ALT);
        assert_eq!(app.tab.id, 0);
        press(&mut app, &ctx, Key::Tab, Modifiers::CTRL.plus(Modifiers::SHIFT));
        assert_eq!(app.tab.id, 0);

        // Turning the option off restores wrapping for all tab-switching shortcuts.
        let mut view = app.view().clone();
        view.stop_at_tab_ends = false;
        app.config.view = view.clone();
        app.apply_view(&ctx, &view);

        press(&mut app, &ctx, Key::ArrowLeft, Modifiers::ALT);
        assert_eq!(app.tab.id, 2);
        press(&mut app, &ctx, Key::ArrowRight, Modifiers::ALT);
        assert_eq!(app.tab.id, 0);
        press(&mut app, &ctx, Key::Tab, Modifiers::CTRL.plus(Modifiers::SHIFT));
        assert_eq!(app.tab.id, 2);
        press(&mut app, &ctx, Key::Tab, Modifiers::CTRL);
        assert_eq!(app.tab.id, 0);
    }


    #[test]
    fn source_and_header_tabs_are_placed_beside_each_other_and_switch_with_alt_o() {
        let (mut app, launch, _hosts, ctx) = app_taking_launches();
        let header = files_named("include/widget.h", "other/include/widget.h");
        let notes = files_named("docs/notes.txt", "other/docs/notes.txt");
        let source = files_named("src/widget.cpp", "other/src/widget.cpp");
        let (first, _d1) = dispatched_launch(OpenDocument::Open(header));
        let (second, _d2) = dispatched_launch(OpenDocument::Open(notes));
        let (third, _d3) = dispatched_launch(OpenDocument::Open(source));
        launch.send(first).unwrap();
        launch.send(second).unwrap();
        launch.send(third).unwrap();
        app.receive_launches(&ctx, false);

        assert_eq!(app.tab_ids(), [2, 0, 1], "cpp is placed immediately before its header");
        assert_eq!(app.tab.id, 2);
        assert!(app.command_state(UiCommand::SwitchSourceHeader).enabled);

        press(&mut app, &ctx, Key::O, Modifiers::ALT);
        assert_eq!(app.tab.id, 0);
        press(&mut app, &ctx, Key::O, Modifiers::ALT);
        assert_eq!(app.tab.id, 2);

        // Extra modifiers do not trigger switching.
        press(&mut app, &ctx, Key::O, Modifiers::ALT.plus(Modifiers::SHIFT));
        assert_eq!(app.tab.id, 2);
        // Test Ctrl+Alt+O directly against handle_tab_shortcuts because egui's consume_shortcut for OPEN_SHORTCUT (Ctrl+O) ignores extra Alt.
        ctx.run_pass(egui::RawInput {
            events: vec![
                egui::Event::ModifiersChanged(Modifiers::ALT.plus(Modifiers::COMMAND)),
                egui::Event::Key {
                    key: Key::O,
                    physical_key: Some(Key::O),
                    pressed: true,
                    repeat: false,
                    modifiers: Modifiers::ALT.plus(Modifiers::COMMAND),
                },
            ],
            ..Default::default()
        }, |ctx| {
            app.handle_tab_shortcuts(ctx);
        })
            .drop_without_applying_deltas();
        assert_eq!(app.tab.id, 2);
        assert!(app.open_dialog.is_none());

        // Unrelated tabs treat Alt+O as a noop and drop macOS Option+O text events.
        app.activate_tab(&ctx, 1);
        assert!(!app.command_state(UiCommand::SwitchSourceHeader).enabled);
        let events = vec![
            egui::Event::ModifiersChanged(Modifiers::ALT),
            egui::Event::Key {
                key: Key::O,
                physical_key: Some(Key::O),
                pressed: true,
                repeat: false,
                modifiers: Modifiers::ALT,
            },
            egui::Event::Text("ø".to_string()),
        ];
        let mut remaining_text = Vec::new();
        ctx.run_pass(egui::RawInput { events, ..Default::default() }, |ctx| {
            app.handle_tab_shortcuts(ctx);
            remaining_text = ctx.input(|input| {
                input.events.iter().filter_map(|event| match event {
                    egui::Event::Text(text) => Some(text.clone()),
                    _ => None,
                }).collect()
            });
        })
            .drop_without_applying_deltas();
        assert_eq!(app.tab.id, 1);
        assert!(remaining_text.is_empty());

        // Closing the partner disables Alt+O; reopening restores it in place and re-enables switching.
        app.close_tab(&ctx, 0, false);
        app.activate_tab(&ctx, 2);
        assert!(!app.command_state(UiCommand::SwitchSourceHeader).enabled);
        press(&mut app, &ctx, Key::O, Modifiers::ALT);
        assert_eq!(app.tab.id, 2);
        app.reopen_tab(&ctx);
        assert_eq!(app.tab.id, 0);
        assert_eq!(app.tab_ids(), [2, 0, 1]);
        assert!(app.command_state(UiCommand::SwitchSourceHeader).enabled);
        app.run_command(&ctx, UiCommand::SwitchSourceHeader);
        assert_eq!(app.tab.id, 2);
    }


    #[test]
    fn opening_header_after_source_via_open_in_tab_places_header_right_after_source() {
        let (mut app, _launch, _hosts, ctx) = app_taking_launches();
        assert!(app.open_in_tab(&ctx, files_named("src/engine.cpp", "b/src/engine.cpp")));
        assert!(app.open_in_tab(&ctx, files_named("README.md", "b/README.md")));
        assert!(app.open_in_tab(&ctx, files_named("include/engine.h", "b/include/engine.h")));
        assert_eq!(app.tab_ids(), [0, 2, 1]);
        assert_eq!(app.tab.id, 2);
        press(&mut app, &ctx, Key::O, Modifiers::ALT);
        assert_eq!(app.tab.id, 0);
    }


    #[test]
    fn batch_launch_pairs_source_and_header_within_batch_and_against_existing_tabs() {
        let (mut app, launch, _hosts, ctx) = app_taking_launches();
        let (existing, _d) = dispatched_launch(OpenDocument::Open(files_named("src/existing.cpp", "b/src/existing.cpp")));
        launch.send(existing).unwrap();
        app.receive_launches(&ctx, false);

        let batch = vec![
            files_named("include/existing.h", "b/include/existing.h"),
            files_named("include/widget.h", "b/include/widget.h"),
            files_named("notes.txt", "b/notes.txt"),
            files_named("src/widget.cpp", "b/src/widget.cpp"),
        ];
        let (batch_event, _done, _canceled) = cli_launch("open-batch", OpenDocument::OpenMany(batch));
        launch.send(batch_event).unwrap();
        app.receive_launches(&ctx, false);

        // existing.h (tab 1) moves right after existing.cpp (tab 0); widget.cpp (tab 3) precedes widget.h (tab 4); notes.txt (tab 2) stays separate.
        assert_eq!(app.tab_ids(), [0, 1, 2, 3, 4]);
        assert_eq!(app.tab.id, 1, "first tab opened in batch stays focused");
        press(&mut app, &ctx, Key::O, Modifiers::ALT);
        assert_eq!(app.tab.id, 0);
        app.activate_tab(&ctx, 3);
        press(&mut app, &ctx, Key::O, Modifiers::ALT);
        assert_eq!(app.tab.id, 4);
    }


    #[test]
    fn multi_module_tabs_only_pair_with_their_matching_module_header() {
        let (mut app, launch, _hosts, ctx) = app_taking_launches();
        for pair in [
            files_named("mod_a/widget.cpp", "b/mod_a/widget.cpp"),
            files_named("mod_a/widget.h", "b/mod_a/widget.h"),
            files_named("mod_b/widget.cpp", "b/mod_b/widget.cpp"),
        ] {
            let (event, _d) = dispatched_launch(OpenDocument::Open(pair));
            launch.send(event).unwrap();
        }
        app.receive_launches(&ctx, false);
        assert_eq!(app.tab_ids(), [0, 1, 2]);
        assert_eq!(app.tab.id, 2);
        press(&mut app, &ctx, Key::O, Modifiers::ALT);
        assert_eq!(app.tab.id, 2, "unpaired duplicate-stem cpp is a noop");
        app.activate_tab(&ctx, 0);
        press(&mut app, &ctx, Key::O, Modifiers::ALT);
        assert_eq!(app.tab.id, 1);
    }


    #[test]
    fn restore_tabs_and_handoff_preserve_manual_header_before_source_order() {
        let (mut app, launch, _hosts, ctx) = app_taking_launches();
        app.config.view.restore_tabs = true;
        let header = files_named("dir/widget.h", "b/dir/widget.h");
        let source = files_named("dir/widget.cpp", "b/dir/widget.cpp");
        app.config.tabs = TabsConfig { open: vec![header.clone(), source.clone()], active: 0 };
        let (request, _restored) = restore_request(false);
        launch.send(request).unwrap();
        app.receive_startup_launches(&ctx);
        assert_eq!(app.tab_ids(), [0, 1]);
        assert_eq!(app.tab.form.files(), Some(header.clone()));

        let (mut app, launch, _hosts, ctx) = app_taking_launches();
        launch.send(LaunchEvent::Handoff(HandoffState {
            tabs: vec![
                crate::RestoredTab { document: HandoffDocument::Open(header.clone()), required_output: None, completion_group: None },
                crate::RestoredTab { document: HandoffDocument::Open(source), required_output: None, completion_group: None },
            ],
            active: 0,
            completions: Vec::new(),
        })).unwrap();
        app.receive_startup_launches(&ctx);
        assert_eq!(app.tab_ids(), [0, 1]);
        assert_eq!(app.tab.form.files(), Some(header));
    }


    #[test]
    fn ctrl_f4_duplicates_ctrl_w_tab_closing() {
        let (mut app, _host, ctx) = app_with_session();
        assert!(app.activate_new_tab(&ctx));
        assert!(app.activate_new_tab(&ctx));
        assert_eq!(app.tab_ids(), [0, 1, 2]);
        assert_eq!(app.tab.id, 2);

        press(&mut app, &ctx, Key::F4, Modifiers::CTRL.plus(Modifiers::SHIFT));
        assert_eq!(app.tab_ids(), [0, 1, 2], "extra modifiers must not close the tab");

        // Test both raw Ctrl and Windows/Linux Ctrl+Command modifier masks.
        press(&mut app, &ctx, Key::F4, Modifiers::CTRL.plus(Modifiers::COMMAND));
        assert_eq!(app.tab_ids(), [0, 1]);
        assert_eq!(app.tab.id, 1);

        press(&mut app, &ctx, Key::F4, Modifiers::CTRL);
        assert_eq!(app.tab_ids(), [0]);
        assert_eq!(app.tab.id, 0);

        // The last tab stays open, matching Ctrl+W.
        press(&mut app, &ctx, Key::F4, Modifiers::CTRL);
        assert_eq!(app.tab_ids(), [0]);
    }


    #[test]
    fn a_forwarded_merge_opens_in_its_own_tab_and_retains_the_other_session() {
        let (mut app, first_host, ctx) = app_with_session();
        app.tab.panes.source_scroll.set(400.0);
        app.tab.panes.find.query = "first".to_string();
        let (hosts, new_hosts) = std::sync::mpsc::channel();
        app.new_client = Box::new(move || {
            let (client, host) = kdiff4_protocol::in_process();
            hosts.send(host).unwrap();
            Ok(client)
        });
        let (launches, incoming) = std::sync::mpsc::channel();
        app.connect_launches(incoming, std::sync::mpsc::channel().0);
        let (first_completion, first_result) = std::sync::mpsc::channel();
        app.tab.completion = Some(TabCompletion::Single { request_id: "open-first".to_string(), sender: first_completion });
        let (completion, result) = std::sync::mpsc::channel();
        let files = OpenFiles {
            a: "second-base.txt".into(),
            b: "second-local.txt".into(),
            output: Some("second.txt".into()),
            ..OpenFiles::default()
        };
        launches.send(LaunchEvent::Request(OpenRequest {
            document: OpenDocument::Open(files.clone()),
            completion: OpenCompletion::TabClosed { request_id: "open-second".to_string(), result: completion, canceled: Arc::default() },
        })).unwrap();
        app.receive_launches(&ctx, false);

        assert_eq!(app.tab_ids(), [0, 1]);
        assert_eq!(app.tab.id, 1);
        assert_eq!(app.tab.panes.source_scroll.offset, 0.0);
        assert!(app.tab.panes.find.query.is_empty());
        let second_host = new_hosts.try_recv().unwrap();
        let opened = second_host.recv().unwrap();
        assert_eq!(opened.command, Command::Open(files));
        app.handle_message(&ctx, HostMessage::Event(Event::Snapshot(resolved_snapshot())));
        app.handle_response(&ctx, opened.id, Ok(()));

        app.switch_tab(&ctx, false);
        assert_eq!(app.tab.id, 0);
        assert_eq!(app.tab.panes.source_scroll.offset, 400.0);
        assert_eq!(app.tab.panes.find.query, "first");
        app.close_tab(&ctx, 1, false);
        assert!(!result.try_recv().unwrap());
        assert_eq!(first_result.try_recv(), Err(std::sync::mpsc::TryRecvError::Empty));
        assert_eq!(sent(app, first_host), []);
    }


    #[test]
    fn closing_the_main_window_returns_success_for_the_saved_last_tab() {
        let (mut app, _host, ctx) = app_with_session();
        let (completion, result) = std::sync::mpsc::channel();
        let output = PathBuf::from("merged.txt");
        app.tab.completion = Some(TabCompletion::Single { request_id: "open-save".to_string(), sender: completion });
        app.tab.required_output = Some(output.clone());
        apply_change(&mut app, Change::OutputSaved(output));
        let save = RequestId(10);
        app.tab.pending.insert(save.clone(), Pending::Save);
        app.handle_response(&ctx, save, Ok(()));
        assert_eq!(result.try_recv(), Err(std::sync::mpsc::TryRecvError::Empty));
        app.close_tab(&ctx, 0, false);
        assert_eq!(result.try_recv(), Err(std::sync::mpsc::TryRecvError::Empty));
        assert_eq!(app.tab_ids(), [0]);
        assert!(app.tab.mirror.is_some());
        assert!(app.close_confirmation.is_none());
        app.exit(&ctx, false);
        assert!(result.try_recv().unwrap());
        assert!(app.exiting);
    }


    #[test]
    fn a_confirmed_save_eases_the_configured_tint_in_and_out() {
        let (mut app, host, ctx) = app_with_session();
        let mut view = ViewConfig::default();
        view.success_blink = config::SuccessBlinkConfig { enabled: true, color: [64, 128, 192], alpha: 160, duration_ms: 400 };
        app.apply_view(&ctx, &view);
        let mut frame = eframe::Frame::_new_kittest();
        let mut harness = egui_kittest::Harness::builder().with_size(egui::vec2(960.0, 640.0))
            .with_accessibility_check(false).with_context_setup(egui_extras::install_image_loaders)
            .build_ui_state(|ui, app: &mut KdiffApp| {
                app.drain_messages(ui.ctx(), true);
                eframe::App::ui(app, ui, &mut frame);
            }, app);
        let blink_alpha = |harness: &egui_kittest::Harness<'_, KdiffApp>| harness.output().shapes.iter().find_map(|shape| match &shape.shape {
            egui::epaint::Shape::Rect(rect) if rect.fill.a() > 0 && rect.fill.a() < 255
                && rect.rect == egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(960.0, 640.0)) => {
                assert_eq!(rect.fill, egui::Color32::from_rgba_unmultiplied(64, 128, 192, rect.fill.a()));
                Some(rect.fill.a())
            }
            _ => None,
        });
        let save = harness.state_mut().send(Command::Save, Pending::Save).unwrap();
        harness.step();
        assert_eq!(blink_alpha(&harness), None);
        host.send(HostMessage::Response(Response {
            id: save,
            result: Err(kdiff4_protocol::ProtocolError { kind: ErrorKind::InvalidRequest, message: "Save failed".to_string() }),
        })).unwrap();
        harness.step();
        assert_eq!(blink_alpha(&harness), None);

        let path = PathBuf::from("merged.txt");
        let save = harness.state_mut().send(Command::SaveAs(path.clone()), Pending::Save).unwrap();
        host.send(HostMessage::Event(Event::Delta(kdiff4_protocol::Delta {
            revision: kdiff4_protocol::Revision(2),
            cause: Some(save.clone()),
            change: Change::OutputSaved(path),
        }))).unwrap();
        host.send(HostMessage::Response(Response { id: save, result: Ok(()) })).unwrap();
        for (time, alpha) in [(1.0, None), (1.05, Some(25)), (1.1, Some(80)), (1.15, Some(135)), (1.2, Some(160)),
            (1.25, Some(135)), (1.3, Some(80)), (1.35, Some(25)), (1.4, None)] {
            harness.input_mut().time = Some(time);
            harness.step();
            assert_eq!(blink_alpha(&harness), alpha, "time {time}");
        }

        harness.state_mut().applied_view.as_mut().unwrap().success_blink.enabled = false;
        let save = harness.state_mut().send(Command::Save, Pending::Save).unwrap();
        host.send(HostMessage::Response(Response { id: save, result: Ok(()) })).unwrap();
        harness.input_mut().time = Some(2.0);
        harness.step();
        harness.input_mut().time = Some(2.2);
        harness.step();
        assert_eq!(blink_alpha(&harness), None);
    }


    /// An app whose new tabs get clients of hosts that are kept, with the launch channel.
    fn app_taking_launches() -> (KdiffApp, std::sync::mpsc::Sender<LaunchEvent>, std::rc::Rc<std::cell::RefCell<Vec<kdiff4_protocol::HostEndpoint>>>, egui::Context) {
        let (app, launch, _restarted, hosts, ctx) = app_taking_launches_with_restart();
        (app, launch, hosts, ctx)
    }


    fn app_taking_launches_with_restart() -> (
        KdiffApp,
        std::sync::mpsc::Sender<LaunchEvent>,
        std::sync::mpsc::Receiver<RestartRequest>,
        std::rc::Rc<std::cell::RefCell<Vec<kdiff4_protocol::HostEndpoint>>>,
        egui::Context,
    ) {
        let (client, host) = kdiff4_protocol::in_process();
        let ctx = egui::Context::default();
        let hosts = std::rc::Rc::new(std::cell::RefCell::new(vec![host]));
        let new_hosts = hosts.clone();
        let mut app = KdiffApp::new(&ctx, client, move || {
            let (client, host) = kdiff4_protocol::in_process();
            new_hosts.borrow_mut().push(host);
            Ok(client)
        });
        app.config = GuiConfig::default();
        app.config_path = None;
        let (launch, incoming) = std::sync::mpsc::channel();
        let (restart, restarted) = std::sync::mpsc::channel();
        app.connect_launches(incoming, restart);
        (app, launch, restarted, hosts, ctx)
    }

    fn files_named(a: &str, b: &str) -> OpenFiles {
        OpenFiles { a: a.into(), b: b.into(), ..OpenFiles::default() }
    }

    fn merge_files_named(a: &str, b: &str, c: &str, output: &str) -> OpenFiles {
        OpenFiles {
            a: a.into(),
            b: b.into(),
            c: Some(c.into()),
            output: Some(output.into()),
            labels: Labels { a: Some("Base".into()), b: Some("Local".into()), c: Some("Remote".into()) },
            allow_missing: Vec::new(),
        }
    }

    fn cli_launch(request_id: &str, document: OpenDocument) -> (LaunchEvent, std::sync::mpsc::Receiver<bool>, Arc<AtomicBool>) {
        let (result, done) = std::sync::mpsc::channel();
        let canceled = Arc::new(AtomicBool::new(false));
        let event = LaunchEvent::Request(OpenRequest {
            document,
            completion: OpenCompletion::TabClosed { request_id: request_id.to_string(), result, canceled: canceled.clone() },
        });
        (event, done, canceled)
    }

    fn dispatched_launch(document: OpenDocument) -> (LaunchEvent, std::sync::mpsc::Receiver<bool>) {
        let (result, done) = std::sync::mpsc::channel();
        (LaunchEvent::Request(OpenRequest { document, completion: OpenCompletion::Dispatched { result } }), done)
    }

    fn restore_request(force: bool) -> (LaunchEvent, std::sync::mpsc::Receiver<bool>) {
        dispatched_launch(OpenDocument::Restore { force })
    }

    fn open_dialog_request() -> (LaunchEvent, std::sync::mpsc::Receiver<bool>) {
        dispatched_launch(OpenDocument::OpenDialog)
    }

    #[test]
    fn a_restore_launch_opens_saved_tabs_only_when_enabled_or_forced() {
        let saved = TabsConfig {
            open: vec![files_named("a1", "b1"), merge_files_named("m-base", "m-local", "m-remote", "m-out"), files_named("a3", "b3")],
            active: 1,
        };

        // Disabled by default: a normal restore request opens nothing.
        let (mut app, launch, _hosts, ctx) = app_taking_launches();
        app.config.tabs = saved.clone();
        let (request, restored) = restore_request(false);
        launch.send(request).unwrap();
        app.receive_startup_launches(&ctx);
        assert!(!restored.try_recv().unwrap(), "restore_tabs is off by default");
        assert!(app.tab.is_blank() && app.background.is_empty());

        // Enabled: opens every saved tab (including merge tabs), activates the previous one, and keeps saved tabs until exit.
        let (mut app, launch, hosts, ctx) = app_taking_launches();
        app.config.view.restore_tabs = true;
        app.config.tabs = saved.clone();
        let (request, restored) = restore_request(false);
        launch.send(request).unwrap();
        app.receive_startup_launches(&ctx);
        assert!(restored.try_recv().unwrap());
        assert_eq!(app.tab_ids().len(), 3);
        assert_eq!(app.tab.form.files(), Some(saved.open[1].clone()));
        assert_eq!(app.tab.required_output, Some(PathBuf::from("m-out")));
        assert!(app.tab.completion.is_none() && app.background.iter().all(|tab| tab.completion.is_none()));
        assert_eq!(app.config.tabs, saved);
        let commands: Vec<Command> = hosts.borrow().iter().map(|host| host.recv().unwrap().command).collect();
        assert_eq!(commands, saved.open.iter().cloned().map(Command::Open).collect::<Vec<_>>());
        assert_eq!(app.remembered_tabs(), saved, "tabs still opening are remembered by their forms");

        // Forced (legacy v0.25.x update restart): restores once and clears saved tabs when restore_tabs is off.
        let (mut app, launch, _hosts, ctx) = app_taking_launches();
        app.config.tabs = saved.clone();
        let (request, restored) = restore_request(true);
        launch.send(request).unwrap();
        app.receive_startup_launches(&ctx);
        assert!(restored.try_recv().unwrap());
        assert_eq!(app.tab_ids().len(), 3);
        assert_eq!(app.config.tabs, TabsConfig::default(), "forced restore consumes one-shot tabs when setting is off");
    }

    #[test]
    fn a_restore_launch_opens_nothing_when_no_tabs_are_saved() {
        let (mut app, launch, _hosts, ctx) = app_taking_launches();
        app.config.view.restore_tabs = true;
        let (request, restored) = restore_request(false);
        launch.send(request).unwrap();
        app.receive_startup_launches(&ctx);
        assert!(!restored.try_recv().unwrap(), "nothing saved");
        assert!(app.tab.is_blank() && app.background.is_empty());
    }


    #[test]
    fn exit_saves_app_tabs_when_restore_tabs_is_enabled_and_preserves_them_for_cli_only_windows() {
        let (mut app, launch, _hosts, ctx) = app_taking_launches();
        app.config.view.restore_tabs = true;
        let app_merge = merge_files_named("app-base", "app-local", "app-remote", "app-out");
        let app_diff = files_named("a3", "b3");
        let (first, _d1) = dispatched_launch(OpenDocument::Open(app_merge.clone()));
        let (cli, _cli_done, _canceled) = cli_launch("open-cli", OpenDocument::Open(files_named("git-a", "git-b")));
        let (third, _d3) = dispatched_launch(OpenDocument::Open(app_diff.clone()));
        launch.send(first).unwrap();
        launch.send(cli).unwrap();
        launch.send(third).unwrap();
        app.receive_launches(&ctx, false);

        app.exit(&ctx, true);
        let saved = TabsConfig { open: vec![app_merge, app_diff], active: 1 };
        assert_eq!(app.config.tabs, saved);

        // A CLI-only window (such as git mergetool) does not wipe previously saved app tabs when it closes.
        let (mut app, launch, _hosts, ctx) = app_taking_launches();
        app.config.view.restore_tabs = true;
        app.config.tabs = saved.clone();
        let (cli, _cli_done, _canceled) = cli_launch("open-git", OpenDocument::Open(merge_files_named("b", "l", "r", "o")));
        launch.send(cli).unwrap();
        app.receive_launches(&ctx, false);
        app.exit(&ctx, true);
        assert_eq!(app.config.tabs, saved);

        // Turning restore_tabs off in Settings clears previously saved tabs immediately.
        let (mut app, _launch, _hosts, ctx) = app_taking_launches();
        app.config.view.restore_tabs = true;
        app.config.tabs = saved;
        app.open_settings(&ctx);
        app.settings.as_mut().unwrap().reset_to_defaults();
        app.close_settings(&ctx, SettingsAction::Ok);
        assert!(!app.config.view.restore_tabs);
        assert_eq!(app.config.tabs, TabsConfig::default());
    }


    #[test]
    fn exit_persists_migrated_config_so_stale_v1_restore_tabs_is_written_as_off() {
        let dir = std::env::temp_dir().join(format!("kdiff4-app-migrate-v2-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("gui.toml");
        std::fs::write(&path, "version = 1\n[view]\nrestore_tabs = true\n").unwrap();

        let loaded = config::load_with_status(&path).unwrap();
        assert!(loaded.migrated);
        let (mut app, _launch, _hosts, ctx) = app_taking_launches();
        app.config = loaded.config;
        app.config_migrated = loaded.migrated;
        app.config_path = Some(path.clone());
        app.config_writable = true;

        app.exit(&ctx, true);
        assert!(!app.config_migrated);
        let reloaded = config::load_with_status(&path).unwrap();
        assert!(!reloaded.migrated);
        assert_eq!(reloaded.config.version, config::CONFIG_VERSION);
        assert!(!reloaded.config.view.restore_tabs);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn normal_exit_clears_saved_tabs_and_update_restart_hands_off_all_open_tabs() {
        let (mut app, launch, restarted, _hosts, ctx) = app_taking_launches_with_restart();
        let app_merge = merge_files_named("app-base", "app-local", "app-remote", "app-out");
        let git_merge = merge_files_named("git-base", "git-local", "git-remote", "git-out");
        let app_diff = files_named("a3", "b3");

        let (first, _d1) = dispatched_launch(OpenDocument::Open(app_merge.clone()));
        let (second, git_done, _git_canceled) = cli_launch("open-git-merge", OpenDocument::Open(git_merge.clone()));
        let (third, _d3) = dispatched_launch(OpenDocument::Open(app_diff.clone()));
        launch.send(first).unwrap();
        launch.send(second).unwrap();
        launch.send(third).unwrap();
        app.receive_launches(&ctx, false);

        assert_eq!(app.tab_ids().len(), 3);
        let expected_app_only = TabsConfig { open: vec![app_merge.clone(), app_diff.clone()], active: 1 };
        assert_eq!(app.remembered_tabs(), expected_app_only);

        // Activate the CLI merge tab and exit for an in-place update restart.
        app.switch_tab(&ctx, false);
        assert_eq!(app.tab.form.files(), Some(git_merge.clone()));
        assert_eq!(app.remembered_tabs().active, 0, "remembered_tabs still excludes CLI tabs");
        app.restart = Some(PathBuf::from("kdiff4-updated.exe"));
        app.exit(&ctx, true);

        let restart = restarted.try_recv().unwrap();
        assert_eq!(restart.exe, PathBuf::from("kdiff4-updated.exe"));
        assert_eq!(restart.active, 1, "active CLI merge tab stays active across update restart");
        assert_eq!(restart.tabs, [
            HandoffTab { document: HandoffDocument::Open(app_merge), required_output: Some("app-out".into()), request_id: None },
            HandoffTab { document: HandoffDocument::Open(git_merge), required_output: Some("git-out".into()), request_id: Some("open-git-merge".into()) },
            HandoffTab { document: HandoffDocument::Open(app_diff), required_output: None, request_id: None },
        ]);
        assert_eq!(git_done.try_recv(), Err(std::sync::mpsc::TryRecvError::Empty), "waiting CLI launcher is not finished during update handoff");
        assert_eq!(app.config.tabs, TabsConfig::default());

        // Normal exit clears any stale saved tabs and reports failure to unfinished CLI callers.
        let (mut app, launch, _restarted, _hosts, ctx) = app_taking_launches_with_restart();
        let (event, normal_done, _canceled) = cli_launch("open-normal", OpenDocument::Open(files_named("n-a", "n-b")));
        launch.send(event).unwrap();
        app.receive_launches(&ctx, false);
        app.config.tabs = expected_app_only;
        app.exit(&ctx, true);
        assert_eq!(app.config.tabs, TabsConfig::default());
        assert_eq!(normal_done.try_recv(), Ok(false));
    }


    #[test]
    fn update_restart_hands_off_partial_batch_prefill_and_skips_canceled_tabs() {
        let (mut app, launch, restarted, _hosts, ctx) = app_taking_launches_with_restart();
        let batch_pairs = vec![files_named("left/1.rs", "right/1.rs"), files_named("left/2.rs", "right/2.rs")];
        let (batch_event, batch_done, _batch_canceled) = cli_launch("open-batch", OpenDocument::OpenMany(batch_pairs.clone()));
        let (prefill_event, prefill_done, _prefill_canceled) = cli_launch(
            "open-prefill",
            OpenDocument::Prefill(vec![(Document::A, "only-a.rs".into()), (Document::D, "out.rs".into())], Labels { a: Some("Left".into()), b: None, c: None }),
        );
        let (canceled_event, _canceled_done, canceled_flag) = cli_launch("open-canceled", OpenDocument::Open(files_named("gone-a", "gone-b")));
        launch.send(batch_event).unwrap();
        launch.send(prefill_event).unwrap();
        launch.send(canceled_event).unwrap();
        app.receive_launches(&ctx, false);

        // Close the first tab of the batch without a mirror so the batch records a failure before restarting.
        app.close_tab(&ctx, 0, true);
        assert_eq!(batch_done.try_recv(), Err(std::sync::mpsc::TryRecvError::Empty));
        canceled_flag.store(true, Ordering::Release);

        app.restart = Some(PathBuf::from("kdiff4-updated.exe"));
        app.exit(&ctx, true);
        let restart = restarted.try_recv().unwrap();
        assert_eq!(restart.tabs.len(), 2, "closed batch sibling and canceled tab are excluded");
        assert_eq!(restart.tabs[0], HandoffTab {
            document: HandoffDocument::Open(batch_pairs[1].clone()),
            required_output: None,
            request_id: Some("open-batch".into()),
        });
        assert_eq!(restart.tabs[1], HandoffTab {
            document: HandoffDocument::Prefill(
                vec![(Document::A, "only-a.rs".into()), (Document::D, "out.rs".into())],
                Labels { a: Some("Left".into()), b: None, c: None },
            ),
            required_output: Some("out.rs".into()),
            request_id: Some("open-prefill".into()),
        });
        assert_eq!(restart.failed_requests, ["open-batch"]);
        assert_eq!(batch_done.try_recv(), Err(std::sync::mpsc::TryRecvError::Empty));
        assert_eq!(prefill_done.try_recv(), Err(std::sync::mpsc::TryRecvError::Empty));
    }


    #[test]
    fn restore_handoff_reopens_merge_and_batch_tabs_and_reattaches_waiters() {
        let (mut app, launch, hosts, ctx) = app_taking_launches();
        let app_merge = merge_files_named("a-base", "a-local", "a-remote", "a-out");
        let git_merge = merge_files_named("g-base", "g-local", "g-remote", "g-out");
        let batch_1 = files_named("dir/1-a.rs", "dir/1-b.rs");
        let batch_2 = files_named("dir/2-a.rs", "dir/2-b.rs");

        let (git_tx, git_rx) = std::sync::mpsc::channel();
        let (batch_tx, batch_rx) = std::sync::mpsc::channel();
        let batch_canceled = Arc::new(AtomicBool::new(false));
        let state = HandoffState {
            tabs: vec![
                crate::RestoredTab { document: HandoffDocument::Open(app_merge.clone()), required_output: Some("a-out".into()), completion_group: None },
                crate::RestoredTab { document: HandoffDocument::Open(git_merge.clone()), required_output: Some("g-out".into()), completion_group: Some(0) },
                crate::RestoredTab { document: HandoffDocument::Open(batch_1.clone()), required_output: None, completion_group: Some(1) },
                crate::RestoredTab { document: HandoffDocument::Open(batch_2.clone()), required_output: None, completion_group: Some(1) },
            ],
            active: 1,
            completions: vec![
                crate::RestoredCompletion { request_id: "open-git".into(), result: git_tx, canceled: Arc::default(), initial_ok: true },
                crate::RestoredCompletion { request_id: "open-batch".into(), result: batch_tx, canceled: batch_canceled.clone(), initial_ok: true },
            ],
        };
        launch.send(LaunchEvent::Handoff(state)).unwrap();
        app.receive_startup_launches(&ctx);

        assert_eq!(app.tab_ids(), [0, 1, 2, 3]);
        assert_eq!(app.tab.id, 1, "active CLI merge tab is restored active");
        assert_eq!(app.tab.form.files(), Some(git_merge.clone()));
        assert_eq!(app.tab.required_output, Some(PathBuf::from("g-out")));
        let commands: Vec<Command> = hosts.borrow().iter().map(|host| host.recv().unwrap().command).collect();
        assert_eq!(commands, [app_merge, git_merge, batch_1, batch_2].map(Command::Open));

        // Saving and closing the re-attached CLI merge tab reports success back to its launcher.
        app.tab.mirror = Some(Mirror::from_snapshot(resolved_snapshot(), false));
        apply_change(&mut app, Change::OutputSaved(PathBuf::from("g-out")));
        let save = RequestId(42);
        app.tab.pending.insert(save.clone(), Pending::Save);
        app.handle_response(&ctx, save, Ok(()));
        app.close_tab(&ctx, 1, false);
        assert_eq!(git_rx.try_recv(), Ok(true));

        // Canceling the re-attached batch closes only both batch tabs and leaves the app merge tab open.
        batch_canceled.store(true, Ordering::Release);
        app.close_canceled_tabs(&ctx);
        assert_eq!(app.tab_ids(), [0]);
        assert_eq!(app.tab.id, 0);
        assert!(matches!(batch_rx.try_recv(), Err(std::sync::mpsc::TryRecvError::Disconnected)));
    }


    #[test]
    fn restore_handoff_preserves_batch_failure_for_a_single_remaining_tab() {
        let (mut app, launch, _hosts, ctx) = app_taking_launches();
        let (batch_tx, batch_rx) = std::sync::mpsc::channel();
        let state = HandoffState {
            tabs: vec![crate::RestoredTab {
                document: HandoffDocument::Open(files_named("a.rs", "b.rs")),
                required_output: None,
                completion_group: Some(0),
            }],
            active: 0,
            completions: vec![crate::RestoredCompletion {
                request_id: "open-batch".into(),
                result: batch_tx,
                canceled: Arc::default(),
                initial_ok: false,
            }],
        };
        launch.send(LaunchEvent::Handoff(state)).unwrap();
        app.receive_startup_launches(&ctx);

        let mut diff_snapshot = resolved_snapshot();
        diff_snapshot.output = None;
        diff_snapshot.merge.clear();
        app.tab.mirror = Some(Mirror::from_snapshot(diff_snapshot, false));
        app.exit(&ctx, false);
        assert_eq!(batch_rx.try_recv(), Ok(false), "prior sibling failure is preserved across handoff");
    }


    #[test]
    fn a_batch_launch_opens_every_pair_focuses_the_first_tab_and_waits_for_all_to_close() {
        let (mut app, launch, hosts, ctx) = app_taking_launches();
        let pairs = vec![files_named("left/a.rs", "right/a.rs"), files_named("left/b.rs", "right/b.rs"), files_named("left/c.rs", "right/c.rs")];
        let (event, result, _canceled) = cli_launch("open-batch", OpenDocument::OpenMany(pairs.clone()));
        launch.send(event).unwrap();
        app.receive_startup_launches(&ctx);

        assert_eq!(app.tab_ids(), [0, 1, 2]);
        assert_eq!(app.tab.id, 0, "the very first tab of the batch must be focused");
        assert_eq!(app.tab.form.files(), Some(pairs[0].clone()));
        assert_eq!(app.remembered_tabs(), TabsConfig::default(), "CLI batch tabs are not remembered");

        let commands: Vec<Command> = hosts.borrow().iter().map(|host| host.recv().unwrap().command).collect();
        assert_eq!(commands, pairs.iter().cloned().map(Command::Open).collect::<Vec<_>>());

        // Deliver a diff snapshot to every opened tab so each tab reports a successful comparison on close.
        let mut diff_snapshot = resolved_snapshot();
        diff_snapshot.output = None;
        diff_snapshot.merge.clear();
        app.tab.mirror = Some(Mirror::from_snapshot(diff_snapshot.clone(), false));
        for tab in &mut app.background {
            tab.mirror = Some(Mirror::from_snapshot(diff_snapshot.clone(), false));
        }

        app.close_tab(&ctx, 0, false);
        assert_eq!(result.try_recv(), Err(std::sync::mpsc::TryRecvError::Empty));
        app.close_tab(&ctx, 1, false);
        assert_eq!(result.try_recv(), Err(std::sync::mpsc::TryRecvError::Empty));
        app.exit(&ctx, false);
        assert_eq!(result.try_recv(), Ok(true));
    }


    #[test]
    fn a_batch_launch_into_an_existing_window_focuses_the_first_new_tab_and_cancels_as_a_group() {
        let (mut app, launch, _hosts, ctx) = app_taking_launches();
        let (existing, _existing_done) = dispatched_launch(OpenDocument::Open(files_named("keep-a", "keep-b")));
        launch.send(existing).unwrap();
        app.receive_launches(&ctx, false);
        assert_eq!(app.tab_ids(), [0]);

        let pairs = vec![files_named("left/1.rs", "right/1.rs"), files_named("left/2.rs", "right/2.rs")];
        let (batch_event, result, canceled) = cli_launch("open-batch", OpenDocument::OpenMany(pairs.clone()));
        launch.send(batch_event).unwrap();
        app.receive_launches(&ctx, false);

        assert_eq!(app.tab_ids(), [0, 1, 2]);
        assert_eq!(app.tab.id, 1, "the first tab of the newly opened batch must be focused");
        assert_eq!(app.tab.form.files(), Some(pairs[0].clone()));

        canceled.store(true, Ordering::Release);
        app.close_canceled_tabs(&ctx);
        assert_eq!(app.tab_ids(), [0], "canceling closes only the batch tabs and keeps existing tabs");
        assert_eq!(app.tab.id, 0);
        assert!(matches!(result.try_recv(), Err(std::sync::mpsc::TryRecvError::Disconnected)));
    }

    #[test]
    fn a_blank_tab_and_a_mirror_without_a_form_are_remembered_by_what_they_show() {
        let (mut app, _host, _ctx) = app_with_session();
        let remembered = app.remembered_tabs();
        assert_eq!(remembered.open.len(), 1);
        assert_eq!((remembered.open[0].a.as_path(), remembered.open[0].b.as_path()), (Path::new("A.txt"), Path::new("B.txt")));
        app.tab.mirror = None;
        assert_eq!(app.remembered_tabs(), TabsConfig::default());
    }

    #[test]
    fn an_open_window_submission_preserves_the_previous_comparison_in_a_tab() {
        let (mut app, first_host, ctx) = app_with_session();
        let (client, host) = kdiff4_protocol::in_process();
        let next_client = std::cell::RefCell::new(Some(client));
        app.new_client = Box::new(move || Ok(next_client.borrow_mut().take().unwrap()));
        let (launch, incoming) = std::sync::mpsc::channel();
        app.connect_launches(incoming, std::sync::mpsc::channel().0);
        let files = OpenFiles { a: "another-a.txt".into(), b: "another-b.txt".into(), ..OpenFiles::default() };
        let (event, dispatched) = dispatched_launch(OpenDocument::Open(files.clone()));
        launch.send(event).unwrap();
        app.receive_launches(&ctx, false);

        assert!(dispatched.try_recv().unwrap());
        assert_eq!(app.tab_ids(), [0, 1]);
        assert!(app.tab.mirror.is_none());
        assert_eq!(host.recv().unwrap().command, Command::Open(files));
        app.switch_tab(&ctx, false);
        assert!(app.tab.mirror.is_some());
        assert_eq!(sent(app, first_host), []);
    }


    #[test]
    fn file_open_and_ctrl_t_open_the_owned_open_dialog_and_block_tab_switching() {
        let (mut app, host, ctx) = app_with_session();
        assert!(app.activate_new_tab(&ctx));
        app.open_form();
        assert!(app.open_dialog.is_some());
        assert!(app.tab_switch_blocked());
        app.open_dialog = None;

        press(&mut app, &ctx, Key::O, Modifiers::COMMAND);
        assert!(app.open_dialog.is_some());
        app.open_dialog = None;

        press(&mut app, &ctx, Key::T, Modifiers::COMMAND);
        assert!(app.open_dialog.is_some());
        assert_eq!(app.tab_ids(), [0, 1]);
        assert_eq!(sent(app, host), []);
    }


    #[test]
    fn open_dialog_launch_shows_dialog_over_empty_workspace_and_allows_settings_after_closing() {
        use egui_kittest::kittest::Queryable;

        let (app, launch, _hosts, _ctx) = app_taking_launches();
        let (request, opened) = open_dialog_request();
        launch.send(request).unwrap();
        let mut harness = egui_kittest::Harness::builder()
            .with_size(egui::vec2(960.0, 640.0))
            .with_accessibility_check(false)
            .with_context_setup(egui_extras::install_image_loaders)
            .build_ui_state(|ui, app: &mut KdiffApp| {
                let mut frame = eframe::Frame::_new_kittest();
                eframe::App::logic(app, ui.ctx(), &mut frame);
                eframe::App::ui(app, ui, &mut frame);
            }, app);
        harness.run();
        assert!(opened.try_recv().unwrap());
        assert!(harness.state().open_dialog.is_some());
        assert!(harness.state().window_enlarged, "first-run empty window must enlarge behind the Open dialog");
        harness.get_by_label("Run");
        harness.get_by_label("Cancel").click();
        harness.run_steps(2);

        assert!(harness.state().open_dialog.is_none());
        assert!(!harness.state().exiting);
        harness.get_by_label("No comparison open");
        harness.get_by_label(EMPTY_WORKSPACE_OPEN_LABEL);
        assert!(harness.query_by_label("Run").is_none(), "empty workspace does not duplicate the inline Open form");

        // Closing the Open dialog leaves the main window usable for Settings and re-opening files.
        let harness_ctx = harness.ctx.clone();
        harness.state_mut().open_settings(&harness_ctx);
        // Settings shows a spinner while the background font scan is still running.
        harness.run_steps(2);
        assert!(harness.state().settings.is_some());
        harness.state_mut().close_settings(&harness_ctx, SettingsAction::Cancel);
        harness.run();
        assert!(harness.state().settings.is_none());

        harness.get_by_label(EMPTY_WORKSPACE_OPEN_LABEL).click();
        harness.run();
        assert!(harness.state().open_dialog.is_some());
    }


    #[test]
    fn submitting_the_open_dialog_reuses_a_blank_tab_then_opens_a_new_tab() {
        use egui_kittest::kittest::Queryable;

        let (mut app, _launch, hosts, _ctx) = app_taking_launches();
        let first = files_named("first-a.txt", "first-b.txt");
        let second = files_named("second-a.txt", "second-b.txt");
        let mut form = OpenForm::default();
        form.set_files(&first);
        app.open_dialog = Some(form);

        let mut harness = egui_kittest::Harness::builder()
            .with_size(egui::vec2(960.0, 640.0))
            .with_accessibility_check(false)
            .with_context_setup(egui_extras::install_image_loaders)
            .build_ui_state(|ui, app: &mut KdiffApp| {
                let mut frame = eframe::Frame::_new_kittest();
                eframe::App::logic(app, ui.ctx(), &mut frame);
                eframe::App::ui(app, ui, &mut frame);
            }, app);
        harness.get_by_label("Run").click();
        harness.run_steps(2);
        assert!(harness.state().open_dialog.is_none());
        assert_eq!(harness.state().tab_ids(), [0], "first comparison reuses the blank tab");
        assert_eq!(hosts.borrow()[0].recv().unwrap().command, Command::Open(first));

        let mut second_form = OpenForm::default();
        second_form.set_files(&second);
        harness.state_mut().open_dialog = Some(second_form);
        harness.run_steps(2);
        harness.get_by_label("Run").click();
        harness.run_steps(2);
        assert!(harness.state().open_dialog.is_none());
        assert_eq!(harness.state().tab_ids(), [0, 1], "subsequent submission opens a new tab");
        assert_eq!(hosts.borrow()[1].recv().unwrap().command, Command::Open(second));
    }


    #[test]
    fn startup_open_dialog_does_not_activate_unless_minimized() {
        let (mut app, launch, _hosts, ctx) = app_taking_launches();
        let (request, opened) = open_dialog_request();
        launch.send(request).unwrap();
        app.receive_launches(&ctx, true);
        assert!(opened.try_recv().unwrap());
        assert!(!app.activate_window);
        assert!(app.open_dialog.is_some());

        let (mut app, launch, _hosts, ctx) = app_taking_launches();
        app.config.window = Some(crate::window_placement::WindowPlacement {
            position: None,
            monitor: None,
            size: [1000.0, 700.0],
            maximized: false,
            minimized: true,
        });
        let (request, opened) = open_dialog_request();
        launch.send(request).unwrap();
        app.receive_launches(&ctx, true);
        assert!(opened.try_recv().unwrap());
        assert!(app.activate_window);
        assert!(app.open_dialog.is_some());
    }


    #[test]
    fn open_files_adopts_matching_preopened_request_on_tab_zero() {
        let (mut app, host, _ctx) = app_with_session();
        let files = files_named("a.txt", "b.txt");
        let id = RequestId(42);
        app.install_preopened(PreopenedRequest { id: id.clone(), files: files.clone(), started_at: Instant::now() });
        assert!(app.open_files(files));
        assert!(app.preopened.is_none());
        assert_eq!(app.tab.pending.get(&id), Some(&Pending::Open));
        assert!(app.tab.job_started.contains_key(&id));
        assert!(host.try_recv().unwrap().is_none(), "must not send a duplicate Command::Open");
    }


    #[test]
    fn open_files_cancels_non_matching_or_unused_preopened_request() {
        let (mut app, host, ctx) = app_with_session();
        let preopened_files = files_named("old-a.txt", "old-b.txt");
        let other_files = files_named("new-a.txt", "new-b.txt");
        app.install_preopened(PreopenedRequest { id: RequestId(7), files: preopened_files.clone(), started_at: Instant::now() });
        assert!(app.open_files(other_files.clone()));
        assert_eq!(sent(app, host), [Command::Cancel, Command::Open(other_files)]);

        let (mut app, host, _ctx) = app_with_session();
        app.install_preopened(PreopenedRequest { id: RequestId(8), files: preopened_files.clone(), started_at: Instant::now() });
        assert!(app.activate_new_tab(&ctx));
        assert!(app.tab.id != 0);
        let tab1_host = {
            let (client, tab1_host) = kdiff4_protocol::in_process();
            app.tab.client = client;
            tab1_host
        };
        assert!(app.open_files(preopened_files.clone()));
        assert_eq!(sent(app, host), [Command::Cancel]);
        assert_eq!(tab1_host.recv().unwrap().command, Command::Open(preopened_files));

        let (mut app, host, _ctx) = app_with_session();
        app.install_preopened(PreopenedRequest { id: RequestId(9), files: files_named("unused-a.txt", "unused-b.txt"), started_at: Instant::now() });
        app.discard_unused_preopened();
        assert_eq!(sent(app, host), [Command::Cancel]);
    }


    #[test]
    fn syntax_highlights_are_requested_before_fold_ranges() {
        let (mut app, host, _ctx) = app_with_session();
        let language = app.tab.language.current().name().to_string();
        app.request_document_analysis();
        assert_eq!(
            sent(app, host),
            [
                Command::FindSyntaxHighlights { language: language.clone(), documents: Document::ALL.to_vec() },
                Command::FindFoldRanges { language: language.clone(), documents: Document::ALL.to_vec() },
                Command::FindScopes { language, documents: Document::ALL.to_vec() },
            ],
        );
    }


    #[test]
    fn open_dialog_launch_acknowledges_at_once_and_waits_for_blocking_dialogs() {
        let (mut app, launch, _hosts, ctx) = app_taking_launches();
        app.open_settings(&ctx);
        let (request, opened) = open_dialog_request();
        launch.send(request).unwrap();
        app.receive_launches(&ctx, false);
        assert!(opened.try_recv().unwrap(), "launcher must not hang while another modal dialog is open");
        assert!(app.activate_window);
        assert!(app.open_dialog.is_none());
        assert!(app.pending_open_dialog);

        app.close_settings(&ctx, SettingsAction::Cancel);
        ctx.run_ui(egui::RawInput::default(), |ui| app.show_open_dialog(ui.ctx())).drop_without_applying_deltas();
        assert!(!app.pending_open_dialog);
        assert!(app.open_dialog.is_some());

        // Another argument-free launch while the Open dialog is already visible acknowledges immediately.
        app.activate_window = false;
        let (second_request, second_opened) = open_dialog_request();
        launch.send(second_request).unwrap();
        app.receive_launches(&ctx, false);
        assert!(second_opened.try_recv().unwrap());
        assert!(app.activate_window);
        assert!(app.open_dialog.is_some());
    }


    #[test]
    fn prefill_and_open_errors_keep_the_inline_form_while_blank_tabs_use_empty_workspace() {
        let (mut app, _host, _ctx) = app_with_session();
        app.tab.mirror = None;
        assert!(!app.shows_tab_form());

        app.tab.form.set_path(Document::A, Path::new("only-a.txt"));
        assert!(app.shows_tab_form());

        app.tab.form = OpenForm::default();
        app.tab.error = Some("cannot read file".into());
        assert!(app.shows_tab_form());
    }


    #[test]
    fn canceling_window_close_after_an_update_clears_pending_restart() {
        use egui_kittest::kittest::Queryable;

        let (mut app, _host, _ctx) = app_with_session();
        app.restart = Some(PathBuf::from("kdiff4-updated.exe"));
        app.close_confirmation = Some(CloseConfirmation::Window);
        let mut harness = egui_kittest::Harness::builder()
            .with_size(egui::vec2(640.0, 480.0))
            .build_ui_state(|ui, app: &mut KdiffApp| {
                app.show_close_confirmation(ui.ctx());
            }, app);
        harness.get_by_label("Cancel").click();
        harness.run();
        assert!(harness.state().close_confirmation.is_none());
        assert_eq!(harness.state().restart, None);
    }


    #[test]
    fn opening_files_from_the_command_line_skips_the_open_form() {
        use egui_kittest::kittest::Queryable;

        let (mut app, host, ctx) = app_with_session();
        app.tab.mirror = None;
        let (launch, incoming) = std::sync::mpsc::channel();
        app.connect_launches(incoming, std::sync::mpsc::channel().0);
        let files = OpenFiles { a: "base.txt".into(), b: "left.txt".into(), ..OpenFiles::default() };
        let (event, _result, _canceled) = cli_launch("open-cli", OpenDocument::Open(files.clone()));
        launch.send(event).unwrap();
        app.receive_launches(&ctx, true);
        assert!(!app.activate_window);
        let harness = egui_kittest::Harness::builder().build_ui_state(|ui, app| {
            app.show_tab_form(ui);
        }, app);
        assert_eq!(harness.state().tab_ids(), [0]);
        assert!(harness.query_by_label("Run").is_none());
        assert!(harness.query_by_label("Opening files…").is_some());
        assert_eq!(host.recv().unwrap().command, Command::Open(files));
    }


    #[test]
    fn the_small_starting_window_is_not_recorded_as_the_placement() {
        let (mut app, _host, _ctx) = app_with_session();
        let starting = egui::Rect::from_min_size(egui::pos2(208.0, 208.0), INITIAL_WINDOW_SIZE.into());
        let viewport = egui::ViewportInfo { outer_rect: Some(starting), inner_rect: Some(starting), ..Default::default() };
        app.record_window_placement(&viewport, 1.0, Some([0, 0]));
        assert_eq!(app.config.window, None);
        assert!(!app.window_placement_changed);
        app.window_enlarged = true;
        app.window_settling = true;
        app.record_window_placement(&viewport, 1.0, Some([0, 0]));
        assert_eq!(app.config.window, None, "the window still reports its starting size right after it was told to grow");
        let maximized = egui::ViewportInfo { maximized: Some(true), inner_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1920.0, 1040.0))), ..Default::default() };
        app.record_window_placement(&maximized, 1.0, Some([0, 0]));
        assert_eq!(app.config.window, None);
        assert!(!app.window_settling);
        let working = egui::Rect::from_min_size(egui::pos2(100.0, 50.0), egui::vec2(1200.0, 800.0));
        let viewport = egui::ViewportInfo { outer_rect: Some(working), inner_rect: Some(working), ..Default::default() };
        app.record_window_placement(&viewport, 1.0, Some([0, 0]));
        assert_eq!(app.config.window.as_ref().map(|saved| saved.size), Some([1200.0, 800.0]));
        assert!(app.window_placement_changed);
    }


    #[test]
    fn the_first_comparison_gives_the_window_a_normal_size_before_maximizing_it_once() {
        let (mut app, _host, ctx) = app_with_session();
        app.tab.mirror = None;
        let mut input = egui::RawInput::default();
        input.viewports.get_mut(&egui::ViewportId::ROOT).unwrap().monitor_size = Some(egui::vec2(1000.0, 600.0));
        let mut output = ctx.run_logic(&input, |ctx| app.handle_message(ctx, HostMessage::Event(Event::Snapshot(resolved_snapshot()))));
        let commands = output.viewport_commands.remove(&egui::ViewportId::ROOT).unwrap();
        assert_eq!(commands, [egui::ViewportCommand::InnerSize(egui::vec2(800.0, 480.0)), egui::ViewportCommand::Maximized(true)]);
        assert!(app.window_enlarged && app.window_settling);
        let mut output = ctx.run_logic(&input, |ctx| app.handle_message(ctx, HostMessage::Event(Event::Snapshot(resolved_snapshot()))));
        assert!(output.viewport_commands.remove(&egui::ViewportId::ROOT).is_none_or(|commands| commands.is_empty()));
    }


    #[test]
    fn prefill_restores_a_minimized_main_window_before_focusing_it() {
        let (mut app, _host, ctx) = app_with_session();
        app.tab.mirror = None;
        let (launch, incoming) = std::sync::mpsc::channel();
        app.connect_launches(incoming, std::sync::mpsc::channel().0);
        let path = PathBuf::from("base.txt");
        let (event, _result, _canceled) = cli_launch("open-prefill", OpenDocument::Prefill(vec![(Document::A, path.clone())], Default::default()));
        launch.send(event).unwrap();
        let mut frame = eframe::Frame::_new_kittest();
        for (minimized, expected) in [(true, egui::ViewportCommand::Minimized(false)), (false, egui::ViewportCommand::Focus)] {
            let mut input = egui::RawInput::default();
            input.viewports.get_mut(&egui::ViewportId::ROOT).unwrap().minimized = Some(minimized);
            let mut output = ctx.run_logic(&input, |ctx| eframe::App::logic(&mut app, ctx, &mut frame));
            assert_eq!(output.viewport_commands.remove(&egui::ViewportId::ROOT).unwrap(), [expected]);
        }
        assert_eq!(app.tab.form.path(Document::A), Some(path));
        assert!(!app.activate_window);
    }


    #[test]
    fn canceling_a_cli_tab_closes_only_that_tab_without_confirmation() {
        let (mut app, launch, _hosts, ctx) = app_taking_launches();
        let (keep, _dispatched) = dispatched_launch(OpenDocument::Open(files_named("keep-a", "keep-b")));
        launch.send(keep).unwrap();
        let (cli_event, _closed, canceled) = cli_launch("open-cli", OpenDocument::Open(files_named("cli-a", "cli-b")));
        launch.send(cli_event).unwrap();
        app.receive_launches(&ctx, false);
        assert_eq!(app.tab_ids(), [0, 1]);
        assert_eq!(app.tab.id, 1);
        let mut snapshot = resolved_snapshot();
        snapshot.output.as_mut().unwrap().modified = true;
        app.handle_message(&ctx, HostMessage::Event(Event::Snapshot(snapshot)));
        assert!(app.tab.may_discard_work());

        canceled.store(true, Ordering::Release);
        app.close_canceled_tabs(&ctx);
        assert_eq!(app.tab_ids(), [0]);
        assert_eq!(app.tab.id, 0);
        assert!(!app.exiting);
        assert!(app.close_confirmation.is_none());
        assert!(app.closed_tabs.is_empty());
    }


    #[test]
    fn canceling_the_only_cli_tab_exits_the_window_without_confirmation() {
        let (mut app, launch, _hosts, ctx) = app_taking_launches();
        let (cli_event, _closed, canceled) = cli_launch("open-cli", OpenDocument::Open(files_named("cli-a", "cli-b")));
        launch.send(cli_event).unwrap();
        app.receive_launches(&ctx, false);
        assert_eq!(app.tab_ids(), [0]);
        let mut snapshot = resolved_snapshot();
        snapshot.output.as_mut().unwrap().modified = true;
        app.handle_message(&ctx, HostMessage::Event(Event::Snapshot(snapshot)));
        assert!(app.tab.may_discard_work());

        canceled.store(true, Ordering::Release);
        app.close_canceled_tabs(&ctx);
        assert!(app.exiting);
        assert!(app.close_confirmation.is_none());
        assert_eq!(app.config.tabs, TabsConfig::default());
    }


    #[test]
    fn canceling_a_queued_cli_launch_drops_it_before_opening() {
        let (mut app, launch, _hosts, ctx) = app_taking_launches();
        let (keep, _dispatched) = dispatched_launch(OpenDocument::Open(files_named("keep-a", "keep-b")));
        launch.send(keep).unwrap();
        app.receive_launches(&ctx, false);
        app.close_confirmation = Some(CloseConfirmation::Window);

        let (cli_event, _closed, canceled) = cli_launch("open-cli", OpenDocument::Open(files_named("cli-a", "cli-b")));
        launch.send(cli_event).unwrap();
        app.receive_launches(&ctx, false);
        assert_eq!(app.waiting_launches.len(), 1);
        assert_eq!(app.tab_ids(), [0]);

        canceled.store(true, Ordering::Release);
        app.close_canceled_tabs(&ctx);
        assert!(app.waiting_launches.is_empty());
        app.close_confirmation = None;
        app.receive_launches(&ctx, false);
        assert_eq!(app.tab_ids(), [0]);
    }


    #[test]
    fn clicking_a_tab_switches_to_its_comparison() {
        use egui_kittest::kittest::Queryable;

        let (mut app, _host, ctx) = app_with_session();
        assert!(app.activate_new_tab(&ctx));
        app.tab.form.set_path(Document::A, Path::new("second.txt"));
        let mut harness = egui_kittest::Harness::builder().with_size(egui::vec2(640.0, 190.0))
            .with_context_setup(egui_extras::install_image_loaders)
            .build_ui_state(|ui, app| app.show_tabs(ui), app);
        harness.get_by_label("A.txt").click();
        harness.run();
        assert_eq!(harness.state().tab.id, 0);
        harness.get_by_label("second.txt").click();
        harness.run();
        assert_eq!(harness.state().tab.id, 1);
        harness.get_by_label("Close A.txt").click();
        harness.run();
        assert_eq!(harness.state().tab.id, 1);
        assert_eq!(harness.state().tab_ids(), [1]);
        assert!(harness.query_by_label("Close second.txt").is_none());
    }


    #[test]
    fn the_tab_strip_scrollbar_stays_below_tab_text_and_does_not_steal_tab_clicks() {
        use egui_kittest::kittest::Queryable;

        let (mut app, _host, ctx) = app_with_session();
        for name in ["second.txt", "third.txt", "fourth.txt", "fifth.txt"] {
            assert!(app.activate_new_tab(&ctx));
            app.tab.form.set_path(Document::A, Path::new(name));
        }
        app.activate_tab(&ctx, 0);
        let mut harness = egui_kittest::Harness::builder().with_size(egui::vec2(340.0, 190.0))
            .with_step_dt(0.05)
            .with_context_setup(|ctx| {
                egui_extras::install_image_loaders(ctx);
                theme::apply_style(ctx, &ViewConfig::default());
            })
            .build_ui_state(|ui, app| app.show_tabs(ui), app);
        harness.run_steps(2);
        let bar = harness.get_by_role(egui::Role::ScrollBar).rect();
        assert_eq!(bar.height(), document_tabs::SCROLL_BAR_WIDTH);
        harness.hover_at(bar.center());
        harness.run_steps(8);

        let bar = harness.get_by_role(egui::Role::ScrollBar).rect();
        let second = harness.get_by_role_and_label(egui::Role::Tab, "second.txt").rect();
        let close = harness.get_by_label("Close second.txt").rect();
        let title = harness.output().shapes.iter().find_map(|shape| match &shape.shape {
            egui::epaint::Shape::Text(text) if text.galley.job.text == "second.txt" => Some(text.visual_bounding_rect()),
            _ => None,
        }).unwrap();
        assert!(bar.top() >= title.bottom(), "scrollbar top {} overlapped tab title bottom {}", bar.top(), title.bottom());
        assert!(bar.top() >= close.bottom(), "scrollbar top {} overlapped close button bottom {}", bar.top(), close.bottom());

        // Click in the lower part of the tab, above the thin scrollbar, where egui's 10 px default bar used to capture clicks.
        let lower_tab = egui::pos2(second.center().x, second.bottom() - 6.0);
        assert!(lower_tab.y < bar.top());
        harness.hover_at(lower_tab);
        harness.step();
        harness.event(egui::Event::PointerButton { pos: lower_tab, button: egui::PointerButton::Primary, pressed: true, modifiers: Modifiers::NONE });
        harness.step();
        harness.event(egui::Event::PointerButton { pos: lower_tab, button: egui::PointerButton::Primary, pressed: false, modifiers: Modifiers::NONE });
        harness.run_steps(2);
        assert_eq!(harness.state().tab.id, 1);
    }


    #[test]
    fn the_tab_strip_is_below_the_toolbar() {
        use egui_kittest::kittest::Queryable;

        let (app, _host, _) = app_with_session();
        let mut frame = eframe::Frame::_new_kittest();
        let harness = egui_kittest::Harness::builder().with_size(egui::vec2(960.0, 640.0))
            .with_accessibility_check(false).with_context_setup(egui_extras::install_image_loaders)
            .build_ui_state(|ui, app| eframe::App::ui(app, ui, &mut frame), app);
        let button = harness.output().shapes.iter().find_map(|shape| match &shape.shape {
            egui::epaint::Shape::Text(text) if text.galley.job.text == OVERVIEW_TOGGLE_LABEL => Some(text.visual_bounding_rect()),
            _ => None,
        }).unwrap();
        let tab = harness.get_by_role_and_label(egui::Role::Tab, "A.txt").rect();
        assert!(button.bottom() <= tab.top());
        let menu = harness.get_by_label("File").rect();
        assert!(menu.bottom() <= button.top());
        assert!(!harness.output().shapes.iter().any(|shape| matches!(&shape.shape,
            egui::epaint::Shape::LineSegment { points: [left, right], .. }
                if left.y == right.y && left.y >= menu.bottom() && left.y < button.top() && right.x - left.x > 900.0)));
        let button_bounds = harness.output().shapes.iter().find_map(|shape| match &shape.shape {
            egui::epaint::Shape::Rect(rect) if rect.stroke.width == 1.0 && rect.rect.contains_rect(button) => Some(rect.rect),
            _ => None,
        }).unwrap();
        assert_eq!(tab.top() - button_bounds.bottom(), 8.0);
        let mut segments = harness.output().shapes.iter().filter_map(|shape| match &shape.shape {
            egui::epaint::Shape::LineSegment { points: [left, right], .. } if left.y == right.y => Some((*left, *right)),
            _ => None,
        });
        assert!(!segments.clone().any(|(left, right)| left.y > button_bounds.bottom() && left.y < tab.top() && right.x - left.x > 900.0));
        assert!(segments.clone().any(|(left, right)| left.x < tab.left() && right.x == tab.left() && (left.y - tab.bottom()).abs() < 1.0));
        assert!(segments.clone().any(|(left, right)| left.x == tab.right() && right.x > tab.right() && (left.y - tab.bottom()).abs() < 1.0));
        assert!(!segments.any(|(left, right)| left.x < tab.center().x && right.x > tab.center().x && (left.y - tab.bottom()).abs() < 1.0));
    }


    #[test]
    fn dragging_a_tab_activates_it_and_moves_the_gap_at_each_midpoint() {
        use egui_kittest::kittest::Queryable;

        let (mut app, _host, ctx) = app_with_session();
        for name in ["second.txt", "third.txt"] {
            assert!(app.activate_new_tab(&ctx));
            app.tab.form.set_path(Document::A, Path::new(name));
        }
        let mut harness = egui_kittest::Harness::builder().with_size(egui::vec2(640.0, 190.0)).with_step_dt(0.01)
            .with_context_setup(egui_extras::install_image_loaders)
            .build_ui_state(|ui, app| app.show_tabs(ui), app);
        let first = harness.get_by_label("A.txt").rect();
        let second = harness.get_by_label("second.txt").rect();
        let third = harness.get_by_label("third.txt").rect();
        let before_midpoint = egui::pos2(second.center().x - 1.0, first.center().y);
        let after_midpoint = egui::pos2(second.center().x + 1.0, first.center().y);
        harness.hover_at(first.center());
        harness.drag_at(first.center());
        harness.hover_at(before_midpoint);
        harness.step();
        assert_eq!(harness.state().tab.id, 0);
        assert!(harness.query_by_label("Close A.txt").is_none());
        assert_eq!(harness.get_by_label("second.txt").rect(), second);
        assert!(harness.output().shapes.iter().any(|shape| matches!(&shape.shape,
            egui::epaint::Shape::Text(text) if text.galley.job.text == "A.txt" && text.pos.x > first.center().x)));
        assert!(!harness.output().shapes.iter().any(|shape| matches!(&shape.shape,
            egui::epaint::Shape::Rect(rect) if rect.rect == first)));

        harness.hover_at(after_midpoint);
        harness.step();
        assert_eq!(harness.get_by_label("second.txt").rect(), second);
        harness.run_steps(5);
        let midway = harness.get_by_label("second.txt").rect().left();
        assert!((midway - (first.left() + second.left()) / 2.0).abs() < 1.0);
        harness.run_steps(5);
        assert_eq!(harness.get_by_label("second.txt").rect(), first);
        assert_eq!(harness.get_by_label("third.txt").rect(), third);
        assert_eq!(harness.state().tab_ids(), [0, 1, 2]);

        harness.hover_at(egui::pos2(first.center().x - 1.0, first.center().y));
        harness.run_steps(11);
        assert_eq!(harness.get_by_label("second.txt").rect(), second);

        let destination = egui::pos2(third.center().x + 1.0, first.center().y);
        harness.hover_at(destination);
        harness.run_steps(11);
        assert_eq!(harness.get_by_label("third.txt").rect(), second);
        let drop_start = harness.get_by_label("A.txt").rect().left();
        harness.drop_at(destination);
        harness.step();
        assert_eq!(harness.state().tab_ids(), [1, 2, 0]);
        assert!((harness.get_by_label("A.txt").rect().left() - drop_start).abs() < 0.2);
        harness.run_steps(5);
        assert!((harness.get_by_label("A.txt").rect().left() - (drop_start + third.left()) / 2.0).abs() < 1.0);
        harness.run_steps(5);
        assert_eq!(harness.get_by_label("A.txt").rect(), third);
        assert!(harness.query_by_label("Close A.txt").is_some());

        harness.hover_at(third.center());
        harness.drag_at(third.center());
        harness.hover_at(first.center() - egui::vec2(1.0, 0.0));
        harness.run_steps(11);
        assert_eq!(harness.get_by_label("second.txt").rect(), second);
        harness.key_press(Key::Escape);
        harness.run_steps(12);
        assert_eq!(harness.get_by_label("second.txt").rect(), first);
        assert_eq!(harness.state().tab_ids(), [1, 2, 0]);
    }


    #[test]
    fn dragging_near_the_edge_scrolls_to_offscreen_tabs() {
        use egui_kittest::kittest::Queryable;

        let (mut app, _host, ctx) = app_with_session();
        for name in ["second.txt", "third.txt", "fourth.txt"] {
            assert!(app.activate_new_tab(&ctx));
            app.tab.form.set_path(Document::A, Path::new(name));
        }
        app.activate_tab(&ctx, 0);
        let mut harness = egui_kittest::Harness::builder().with_size(egui::vec2(340.0, 190.0)).with_step_dt(0.02)
            .with_context_setup(egui_extras::install_image_loaders)
            .build_ui_state(|ui, app| app.show_tabs(ui), app);
        let first = harness.get_by_label("A.txt").rect().center();
        let edge = egui::pos2(331.0, first.y);
        harness.hover_at(first);
        harness.drag_at(first);
        harness.hover_at(edge);
        harness.run_steps(60);
        harness.drop_at(edge);
        harness.run_steps(10);
        assert_eq!(harness.state().tab_ids(), [1, 2, 3, 0]);
        assert!(harness.get_by_label("A.txt").rect().center().x < 340.0);
    }


    #[test]
    fn tab_navigation_close_and_reopen_follow_the_reordered_strip() {
        let (mut app, _host, ctx) = app_with_session();
        for name in ["second.txt", "third.txt"] {
            assert!(app.activate_new_tab(&ctx));
            app.tab.form.set_path(Document::A, Path::new(name));
        }
        press(&mut app, &ctx, Key::ArrowLeft, Modifiers::ALT.plus(Modifiers::SHIFT));
        assert_eq!(app.tab_ids(), [0, 2, 1]);
        press(&mut app, &ctx, Key::ArrowRight, Modifiers::ALT);
        assert_eq!(app.tab.id, 1);
        press(&mut app, &ctx, Key::ArrowLeft, Modifiers::ALT);
        assert_eq!(app.tab.id, 2);
        press(&mut app, &ctx, Key::W, Modifiers::COMMAND);
        assert_eq!(app.tab.id, 1);
        assert_eq!(app.tab_ids(), [0, 1]);
        press(&mut app, &ctx, Key::T, Modifiers::COMMAND.plus(Modifiers::SHIFT));
        assert_eq!(app.tab.id, 2);
        assert_eq!(app.tab_ids(), [0, 2, 1]);
        press(&mut app, &ctx, Key::ArrowRight, Modifiers::ALT);
        press(&mut app, &ctx, Key::W, Modifiers::COMMAND);
        assert_eq!(app.tab.id, 2);
        assert_eq!(app.tab_ids(), [0, 2]);
    }


    #[test]
    fn closing_a_middle_tab_slides_only_the_tabs_to_its_right() {
        use egui_kittest::kittest::Queryable;

        let (mut app, _host, ctx) = app_with_session();
        for name in ["second.txt", "third.txt", "fourth.txt"] {
            assert!(app.activate_new_tab(&ctx));
            app.tab.form.set_path(Document::A, Path::new(name));
        }
        let mut harness = egui_kittest::Harness::builder().with_size(egui::vec2(760.0, 190.0)).with_step_dt(0.01)
            .with_context_setup(egui_extras::install_image_loaders)
            .build_ui_state(|ui, app| app.show_tabs(ui), app);
        let left = harness.get_by_label("A.txt").rect();
        let target = harness.get_by_label("second.txt").rect();
        let third = harness.get_by_label("third.txt").rect();
        let fourth = harness.get_by_label("fourth.txt").rect();
        let shift = third.left() - target.left();
        harness.get_by_label("Close second.txt").click();
        for _ in 0..5 {
            harness.step();
            if harness.state().tab_ids() == [0, 2, 3] {
                break;
            }
        }
        assert_eq!(harness.state().tab_ids(), [0, 2, 3]);
        harness.run_steps(5);
        assert!(harness.query_by_label("second.txt").is_none());
        assert_eq!(harness.get_by_label("A.txt").rect(), left);
        for (name, start) in [("third.txt", third), ("fourth.txt", fourth)] {
            let midway = harness.get_by_label(name).rect();
            assert!((start.left() - midway.left() - shift * 0.5).abs() < 1.0);
            assert_eq!(midway.size(), start.size());
        }
        harness.run_steps(5);
        assert_eq!(harness.get_by_label("third.txt").rect(), target);
        assert_eq!(harness.get_by_label("fourth.txt").rect(), third);
    }


    #[test]
    fn closing_a_modified_tab_requires_confirmation() {
        use egui_kittest::kittest::Queryable;

        let (mut app, _host, ctx) = app_with_session();
        let mut snapshot = resolved_snapshot();
        snapshot.output.as_mut().unwrap().modified = true;
        app.tab.mirror = Some(Mirror::from_snapshot(snapshot, true));
        app.close_tab(&ctx, 0, false);
        assert!(app.close_confirmation.is_none());
        assert!(app.activate_new_tab(&ctx));
        app.activate_tab(&ctx, 0);
        app.close_tab(&ctx, 0, false);
        assert_eq!(app.close_confirmation, Some(CloseConfirmation::Tab(0)));
        assert_eq!(app.tab.id, 0);

        let mut harness = egui_kittest::Harness::builder()
            .build_ui_state(|ui, app| app.show_close_confirmation(ui.ctx()), app);
        harness.get_by_label("Discard Changes").click();
        harness.run();
        assert_eq!(harness.state().tab_ids(), [1]);
        assert!(harness.state().close_confirmation.is_none());
    }


    #[test]
    fn opening_jumps_to_the_snapshot_region_or_stays_at_the_top() {
        for current in [Some(0), Some(1), None] {
            let (mut app, _host, ctx) = app_with_session();
            app.tab.panes.source_scroll.set(400.0);
            app.tab.panes.output_scroll.set(200.0);
            for scroll in app.tab.panes.pane_scrolls.iter_mut() {
                scroll.set(300.0);
            }
            app.tab.panes.jump = Some(0);
            app.tab.panes.set_caret(Document::D, Cursor::at(Position { line: 0, column: 0 }), None);
            app.send(Command::Open(kdiff4_protocol::OpenFiles::default()), Pending::Open);
            let mut snapshot = resolved_snapshot();
            snapshot.current_region = current.clone();
            if current == Some(1) {
                snapshot.documents[0].text.truncate(2);
                snapshot.documents[0].lines.truncate(1);
                snapshot.comparison.regions[1].hunks[0] = 1..1;
                snapshot.comparison.regions[1].rows[0].lines[0] = None;
                snapshot.comparison.regions[1].status = kdiff4_protocol::engine::RegionStatus::Diff(kdiff4_protocol::engine::HunkChange::Added);
            }
            app.handle_message(&ctx, HostMessage::Event(Event::Snapshot(snapshot)));
            assert_eq!(app.tab.panes.jump, current);
            assert_eq!(app.tab.panes.source_scroll.offset, 0.0);
            assert_eq!(app.tab.panes.output_scroll.offset, 0.0);
            assert!(app.tab.panes.pane_scrolls.iter().all(|scroll| scroll.offset == 0.0));
            match current {
                Some(region) => {
                    assert_eq!(app.caret_region(), Some(region));
                    assert_eq!(app.tab.panes.caret.unwrap().0, Document::A);
                    assert!(app.tab.panes.caret_hidden);
                    assert_eq!(app.tab.panes.void_row, (region == 1).then_some(1));
                }
                None => assert!(app.tab.panes.caret.is_none()),
            }
        }
    }


    #[test]
    fn resync_snapshot_does_not_jump_to_the_current_region() {
        let (mut app, _host, ctx) = app_with_session();
        app.tab.panes.source_scroll.set(400.0);
        let mut snapshot = resolved_snapshot();
        snapshot.current_region = Some(1);
        app.handle_message(&ctx, HostMessage::Event(Event::Snapshot(snapshot)));
        assert_eq!(app.tab.panes.jump, None);
        assert_eq!(app.tab.panes.source_scroll.offset, 400.0);
    }


    fn press(app: &mut KdiffApp, ctx: &egui::Context, key: Key, modifiers: Modifiers) {
        let events = vec![
            egui::Event::ModifiersChanged(modifiers),
            egui::Event::Key {
                key,
                physical_key: Some(key),
                pressed: true,
                repeat: false,
                modifiers,
            },
        ];
        ctx.run_pass(egui::RawInput { events, ..Default::default() }, |ctx| {
            app.handle_tab_shortcuts(ctx);
            app.handle_shortcuts(ctx);
        })
            .drop_without_applying_deltas();
    }

    /// What the app sent to the engine, in order. Drops the app, which ends the transport.
    fn sent(app: KdiffApp, host: kdiff4_protocol::HostEndpoint) -> Vec<Command> {
        drop(app);
        std::iter::from_fn(|| host.recv()).map(|request| request.command).collect()
    }

    /// Gives the mirror this change, the way a delta from the host does.
    fn apply_change(app: &mut KdiffApp, change: Change) {
        let mirror = app.tab.mirror.as_mut().unwrap();
        let revision = mirror.revision();
        mirror.apply_delta(kdiff4_protocol::Delta {
            revision: kdiff4_protocol::Revision(revision.0 + 1),
            cause: None,
            change,
        });
    }

    /// The app's output gets a path, and the line ending style `eol`.
    fn name_output(app: &mut KdiffApp, eol: EolChoice) {
        apply_change(app, Change::OutputPathChanged(Some(PathBuf::from("out.txt"))));
        apply_change(app, Change::OutputEolChanged(eol));
    }

    fn mark(document: Document, number: u32, lines: std::ops::Range<usize>) -> kdiff4_protocol::AlignmentMark {
        kdiff4_protocol::AlignmentMark {
            document,
            number,
            lines,
            status: kdiff4_protocol::MarkStatus::Pending,
            replaced_by: None,
            heuristic: false,
        }
    }

    /// Gives the mirror these marks, the way a delta from the host does.
    fn set_marks(app: &mut KdiffApp, marks: Vec<kdiff4_protocol::AlignmentMark>, changed: bool) {
        let change = Change::AlignmentsChanged(kdiff4_protocol::Alignments { marks, changed, ..Default::default() });
        let mirror = app.tab.mirror.as_mut().unwrap();
        let revision = mirror.revision();
        mirror.apply_delta(kdiff4_protocol::Delta {
            revision: kdiff4_protocol::Revision(revision.0 + 1),
            cause: None,
            change,
        });
    }

    #[test]
    fn saving_without_a_line_ending_conflict_saves_at_once() {
        let (mut app, host, ctx) = app_with_session();
        name_output(&mut app, EolChoice::Style(EolStyle::CrLf));
        press(&mut app, &ctx, Key::S, Modifiers::COMMAND);
        assert!(app.tab.eol_prompt.is_none());
        assert_eq!(sent(app, host), [Command::Save]);
    }

    #[test]
    fn saving_in_a_line_ending_conflict_asks_for_the_style_instead() {
        let (mut app, host, ctx) = app_with_session();
        name_output(&mut app, EolChoice::Conflict);
        press(&mut app, &ctx, Key::S, Modifiers::COMMAND);
        assert_eq!(app.tab.eol_prompt, Some(PendingSave::Save));
        assert_eq!(sent(app, host), []);
    }

    #[test]
    fn choosing_a_style_sets_it_and_then_saves() {
        let (mut app, host, _ctx) = app_with_session();
        name_output(&mut app, EolChoice::Conflict);
        app.tab.eol_prompt = Some(PendingSave::Save);
        app.answer_eol_prompt(EolAnswer::Use(EolStyle::CrLf));
        assert!(app.tab.eol_prompt.is_none());
        assert_eq!(sent(app, host), [Command::SetOutputEol(EolStyle::CrLf), Command::Save]);
    }

    #[test]
    fn choosing_a_style_for_save_as_saves_to_the_picked_path() {
        let (mut app, host, _ctx) = app_with_session();
        app.tab.eol_prompt = Some(PendingSave::SaveAs(PathBuf::from("elsewhere.txt")));
        app.answer_eol_prompt(EolAnswer::Use(EolStyle::Cr));
        assert_eq!(sent(app, host), [Command::SetOutputEol(EolStyle::Cr), Command::SaveAs(PathBuf::from("elsewhere.txt"))]);
    }

    #[test]
    fn cancelling_the_line_ending_question_saves_nothing() {
        let (mut app, host, _ctx) = app_with_session();
        app.tab.eol_prompt = Some(PendingSave::Save);
        app.answer_eol_prompt(EolAnswer::Cancel);
        assert!(app.tab.eol_prompt.is_none());
        assert_eq!(sent(app, host), []);
    }

    #[test]
    fn the_line_ending_question_closes_with_the_window() {
        let (mut app, host, ctx) = app_with_session();
        app.tab.eol_prompt = Some(PendingSave::Save);
        ctx.run_pass(egui::RawInput::default(), |ctx| app.show_eol_prompt(ctx)).drop_without_applying_deltas();
        let events = vec![egui::Event::Key {
            key: Key::Escape,
            physical_key: Some(Key::Escape),
            pressed: true,
            repeat: false,
            modifiers: Modifiers::NONE,
        }];
        ctx.run_pass(egui::RawInput { events, ..Default::default() }, |ctx| app.show_eol_prompt(ctx)).drop_without_applying_deltas();
        assert!(app.tab.eol_prompt.is_none());
        assert_eq!(sent(app, host), []);
    }

    #[test]
    fn ctrl_space_marks_the_lines_of_the_selection() {
        let (mut app, host, ctx) = app_with_session();
        app.tab.panes.set_caret(
            Document::B,
            Cursor {
                anchor: Position { line: 0, column: 0 },
                head: Position { line: 1, column: 1 },
            },
            None,
        );
        press(&mut app, &ctx, Key::Space, Modifiers::COMMAND);
        assert_eq!(
            sent(app, host),
            [Command::MarkAlignment {
                document: Document::B,
                lines: 0..2
            }]
        );
    }

    #[test]
    fn marking_needs_lines_of_a_source_document() {
        let (mut app, host, ctx) = app_with_session();
        press(&mut app, &ctx, Key::Space, Modifiers::COMMAND);
        app.tab.panes.set_caret(Document::D, Cursor::at(Position { line: 0, column: 0 }), None);
        press(&mut app, &ctx, Key::Space, Modifiers::COMMAND);
        press(&mut app, &ctx, Key::Space, Modifiers::COMMAND.plus(Modifiers::SHIFT));
        app.tab.panes.set_caret(Document::A, Cursor::at(Position { line: 1, column: 0 }), Some(1));
        press(&mut app, &ctx, Key::Space, Modifiers::COMMAND);
        assert!(app.tab.status.as_ref().is_some_and(|status| status.is_error));
        assert_eq!(sent(app, host), []);
    }

    #[test]
    fn ctrl_shift_space_marks_the_function_around_the_caret_line() {
        let (mut app, host, ctx) = app_with_session();
        let language = app.tab.language.current().name().to_string();
        app.tab.panes.set_caret(Document::A, Cursor::at(Position { line: 1, column: 1 }), None);
        press(&mut app, &ctx, Key::Space, Modifiers::COMMAND.plus(Modifiers::SHIFT));
        assert_eq!(sent(app, host), [Command::MarkFunctionAlignment { document: Document::A, line: 1, language }]);
    }

    #[test]
    fn ctrl_y_applies_the_alignments_instead_of_redoing() {
        let (mut app, host, ctx) = app_with_session();
        press(&mut app, &ctx, Key::Y, Modifiers::COMMAND);
        assert!(app.tab.status.as_ref().is_some_and(|status| !status.is_error), "nothing to apply says so");
        set_marks(&mut app, vec![mark(Document::A, 1, 0..1)], true);
        press(&mut app, &ctx, Key::Y, Modifiers::COMMAND);
        press(&mut app, &ctx, Key::Z, Modifiers::COMMAND.plus(Modifiers::SHIFT));
        assert_eq!(sent(app, host), [Command::ApplyAlignments { confirmed: false }, Command::Redo]);
    }

    #[test]
    fn ctrl_shift_numbers_choose_everywhere_for_available_sources() {
        let (mut app, host, ctx) = app_with_session();
        let modifiers = Modifiers::COMMAND.plus(Modifiers::SHIFT);
        press(&mut app, &ctx, Key::Num1, modifiers);
        press(&mut app, &ctx, Key::Num2, modifiers);
        press(&mut app, &ctx, Key::Num3, modifiers);
        let base = kdiff4_protocol::Revision(1);
        assert_eq!(sent(app, host), [
            Command::ChooseEverywhere { base, document: Document::A, confirmed: false },
            Command::ChooseEverywhere { base, document: Document::B, confirmed: false },
        ]);
    }


    #[test]
    fn f5_reloads_the_files() {
        let (mut app, host, ctx) = app_with_session();
        press(&mut app, &ctx, Key::F5, Modifiers::NONE);
        assert_eq!(sent(app, host), [Command::Reload { confirmed: false }]);
    }

    #[test]
    fn swapping_sides_opens_a_and_b_the_other_way_round_with_their_labels() {
        let (mut app, host, ctx) = app_with_session();
        let files = app.tab.reopen_files().unwrap();
        assert!(files.c.is_none());
        app.run_command(&ctx, UiCommand::SwapSides);
        let swapped = OpenFiles {
            a: files.b.clone(),
            b: files.a.clone(),
            labels: kdiff4_protocol::Labels { a: files.labels.b.clone(), b: files.labels.a.clone(), c: None },
            ..files
        };
        assert_eq!(sent(app, host), [Command::Open(swapped)]);
    }

    #[test]
    fn swapping_sides_of_three_documents_keeps_the_base() {
        let (mut app, _host, _ctx) = app_with_session();
        let mut snapshot = resolved_snapshot();
        let mut c = snapshot.documents[1].clone();
        c.document = Document::C;
        c.path = PathBuf::from("c.txt");
        c.label = Some("theirs".to_string());
        snapshot.documents.push(c);
        app.tab.mirror = Some(Mirror::from_snapshot(snapshot, false));
        let files = app.tab.reopen_files().unwrap();
        let swapped = app.swapped_files().unwrap();
        assert_eq!(swapped.a, files.a);
        assert_eq!((swapped.b.clone(), swapped.c.clone()), (PathBuf::from("c.txt"), Some(files.b.clone())));
        assert_eq!((swapped.labels.a, swapped.labels.b, swapped.labels.c), (files.labels.a, Some("theirs".to_string()), files.labels.b));
        assert_eq!(swapped.output, files.output);
    }

    #[test]
    fn swapping_sides_needs_a_session() {
        let (mut app, host, ctx) = app_with_session();
        app.tab.mirror = None;
        assert!(!app.command_state(UiCommand::SwapSides).enabled);
        app.run_command(&ctx, UiCommand::SwapSides);
        assert_eq!(sent(app, host), []);
    }

    #[test]
    fn the_path_commands_copy_from_the_pane_with_the_caret() {
        let (mut app, _host, ctx) = app_with_session();
        for command in [UiCommand::CopyPath, UiCommand::CopyFileName, UiCommand::RevealFile] {
            assert!(!app.command_state(command).enabled, "{command:?} needs a caret");
        }
        let path = app.path_of(Document::B).unwrap();
        app.tab.panes.caret = Some((Document::B, Cursor::default()));
        assert!(app.command_state(UiCommand::RevealFile).enabled);
        let copied = |app: &mut KdiffApp, run: &dyn Fn(&mut KdiffApp, &egui::Context)| {
            let mut output = ctx.run_ui(egui::RawInput::default(), |ui| run(app, ui.ctx()));
            output.textures_delta.clear();
            output
                .platform_output
                .commands
                .iter()
                .find_map(|command| match command {
                    egui::OutputCommand::CopyText(text) => Some(text.clone()),
                    _ => None,
                })
        };
        assert_eq!(copied(&mut app, &|app, ctx| app.run_command(ctx, UiCommand::CopyPath)), Some(path.display().to_string()));
        assert_eq!(copied(&mut app, &|app, ctx| app.run_command(ctx, UiCommand::CopyFileName)), path.file_name().map(|name| name.to_string_lossy().into_owned()));
        assert_eq!(copied(&mut app, &|app, ctx| app.handle_pane_action(ctx, PaneAction::CopyPath(Document::A))), app.path_of(Document::A).map(|path| path.display().to_string()), "a header copies its own path, wherever the caret is");
    }

    #[test]
    fn a_document_without_a_path_has_nothing_to_copy() {
        let (mut app, _host, ctx) = app_with_session();
        let mut snapshot = resolved_snapshot();
        snapshot.output.as_mut().unwrap().path = None;
        app.tab.mirror = Some(Mirror::from_snapshot(snapshot, false));
        app.tab.panes.caret = Some((Document::D, Cursor::default()));
        assert!(!app.command_state(UiCommand::CopyPath).enabled);
        let mut output = ctx.run_ui(egui::RawInput::default(), |ui| app.handle_pane_action(ui.ctx(), PaneAction::CopyPath(Document::D)));
        output.textures_delta.clear();
        assert!(output.platform_output.commands.is_empty());
    }

    #[test]
    fn f5_does_nothing_without_a_session() {
        let (mut app, host, ctx) = app_with_session();
        app.tab.mirror = None;
        press(&mut app, &ctx, Key::F5, Modifiers::NONE);
        assert_eq!(sent(app, host), []);
    }

    #[test]
    fn the_status_says_the_files_were_reloaded() {
        let (mut app, _host, ctx) = app_with_session();
        let id = app.send(Command::Reload { confirmed: false }, Pending::Reload).unwrap();
        app.handle_response(&ctx, id, Ok(()));
        assert!(app.tab.status.as_ref().is_some_and(|status| !status.is_error && status.text.starts_with("Reloaded.")));
    }

    #[test]
    fn ctrl_m_toggles_the_minimap() {
        let (mut app, _host, ctx) = app_with_session();
        let shown = app.view().show_minimap;
        press(&mut app, &ctx, Key::M, Modifiers::COMMAND);
        assert_eq!(app.view().show_minimap, !shown);
        press(&mut app, &ctx, Key::G, Modifiers::COMMAND);
        assert_eq!(app.view().show_minimap, !shown, "Ctrl+G no longer toggles it");
    }

    #[test]
    fn ctrl_shift_a_opens_and_closes_the_command_palette() {
        let (mut app, _host, ctx) = app_with_session();
        press(&mut app, &ctx, Key::A, Modifiers::COMMAND.plus(Modifiers::SHIFT));
        assert!(app.palette.is_some());
        press(&mut app, &ctx, Key::A, Modifiers::COMMAND.plus(Modifiers::SHIFT));
        assert!(app.palette.is_none());
    }

    #[test]
    fn f1_opens_keyboard_shortcuts_and_the_palette_stays_shut_under_it() {
        let (mut app, _host, ctx) = app_with_session();
        press(&mut app, &ctx, Key::F1, Modifiers::NONE);
        assert!(app.shortcuts_dialog.is_some());
        assert!(!app.command_state(UiCommand::CommandPalette).enabled);
        press(&mut app, &ctx, Key::A, Modifiers::COMMAND.plus(Modifiers::SHIFT));
        assert!(app.palette.is_none());
    }

    #[test]
    fn a_choice_from_a_pane_toggles_the_document_in_that_region_without_a_caret() {
        let (mut app, host, ctx) = app_with_session();
        assert!(app.tab.panes.caret.is_none());
        app.handle_pane_action(&ctx, PaneAction::Choose(0, Document::A));
        app.handle_pane_action(&ctx, PaneAction::Choose(1, Document::A));
        let choices: Vec<(usize, kdiff4_protocol::Choice)> = sent(app, host)
            .into_iter()
            .filter_map(|command| match command {
                Command::SetChoice { region, choice, .. } => Some((region, choice)),
                _ => None,
            })
            .collect();
        assert_eq!(choices, [(0, kdiff4_protocol::Choice::Hunks(vec![Document::B, Document::A])), (1, kdiff4_protocol::Choice::Unresolved)]);
    }

    #[test]
    fn undo_and_redo_from_the_menu_of_d_are_sent_to_the_engine() {
        let (mut app, host, ctx) = app_with_session();
        app.handle_pane_action(&ctx, PaneAction::Undo);
        app.handle_pane_action(&ctx, PaneAction::Redo);
        let commands = sent(app, host);
        assert!(commands.contains(&Command::Undo) && commands.contains(&Command::Redo));
    }

    #[test]
    fn paste_from_the_menu_of_d_asks_for_the_clipboard() {
        let (mut app, _host, ctx) = app_with_session();
        let mut output = ctx.run_logic(&egui::RawInput::default(), |ctx| app.handle_pane_action(ctx, PaneAction::Paste));
        assert_eq!(output.viewport_commands.remove(&egui::ViewportId::ROOT).unwrap(), [egui::ViewportCommand::RequestPaste]);
    }

    #[test]
    fn the_toolbar_goes_to_conflicts_and_chooses_for_the_region_with_the_caret() {
        use egui_kittest::kittest::{NodeT, Queryable};
        let (mut app, host, _ctx) = app_with_session();
        app.tab.panes.caret = Some((Document::A, Default::default()));
        assert!(app.chosen_at_caret(Document::B) && !app.chosen_at_caret(Document::A));
        let mut harness = egui_kittest::Harness::builder().with_size(egui::vec2(1200.0, 200.0)).with_context_setup(egui_extras::install_image_loaders).build_ui_state(|ui, app: &mut KdiffApp| app.show_toolbar(ui), app);
        harness.run_steps(3);
        assert_eq!(harness.get_by_label("B").accesskit_node().toggled(), Some(egui::accesskit::Toggled::True));
        assert_eq!(harness.get_by_label("A").accesskit_node().toggled(), Some(egui::accesskit::Toggled::False));
        assert!(harness.get_by_label("C").accesskit_node().is_disabled(), "the merge has two sources");
        harness.get_by_label("Next Conflict").click();
        harness.run_steps(2);
        harness.get_by_label("A").click();
        harness.run_steps(2);
        let commands = sent(harness.into_state(), host);
        assert!(commands.iter().any(|command| matches!(command, Command::Navigate { to: Navigation::NextConflict, .. })));
        assert!(commands.iter().any(|command| matches!(command, Command::SetChoice { region: 0, choice: kdiff4_protocol::Choice::Hunks(documents), .. } if *documents == [Document::B, Document::A])));
    }


    #[test]
    fn resolving_all_conflicts_clears_a_stale_void_row_and_keeps_conflict_navigation_enabled() {
        use egui_kittest::kittest::{NodeT, Queryable};
        let (mut app, host, ctx) = app_on_a_conflict_marker();
        let region = app.tab.mirror.as_ref().unwrap().comparison().regions[0].clone();
        let delta = kdiff4_protocol::Delta {
            revision: kdiff4_protocol::Revision(2),
            cause: None,
            change: kdiff4_protocol::Change::OutputEdited {
                range: 0..0,
                text: "b\n".to_string(),
                modified: true,
                merge: kdiff4_protocol::MergeUpdate {
                    at: 0,
                    removed: 1,
                    regions: vec![region],
                    merge: vec![kdiff4_protocol::RegionMerge {
                        choice: kdiff4_protocol::Choice::Hunks(vec![Document::B]),
                        edited: false,
                        ai_resolved: false,
                        output_lines: 1,
                    }],
                },
            },
        };
        app.handle_message(&ctx, HostMessage::Event(kdiff4_protocol::Event::Delta(delta)));
        assert_eq!(app.tab.mirror.as_ref().unwrap().unresolved_count(), 0);
        assert_eq!(app.tab.panes.void_row, None);
        assert_eq!(app.caret_region(), Some(0));
        let mut harness = egui_kittest::Harness::builder().with_size(egui::vec2(1200.0, 200.0)).with_context_setup(egui_extras::install_image_loaders).build_ui_state(|ui, app: &mut KdiffApp| app.show_toolbar(ui), app);
        harness.run_steps(3);
        assert!(!harness.get_by_label("Prev Conflict").accesskit_node().is_disabled());
        assert!(!harness.get_by_label("Next Conflict").accesskit_node().is_disabled());
        harness.get_by_label("Prev Conflict").click();
        harness.run_steps(2);
        let commands = sent(harness.into_state(), host);
        assert!(commands.iter().any(|command| matches!(command, Command::Navigate { from: Some(0), to: Navigation::PreviousConflict, .. })));
    }

    #[test]
    fn the_merge_buttons_of_the_toolbar_need_a_merge() {
        use egui_kittest::kittest::{NodeT, Queryable};
        let (mut app, _host, _ctx) = app_with_session();
        app.tab.mirror = None;
        let mut harness = egui_kittest::Harness::builder().with_size(egui::vec2(1200.0, 200.0)).with_context_setup(egui_extras::install_image_loaders).build_ui_state(|ui, app: &mut KdiffApp| app.show_toolbar(ui), app);
        harness.run_steps(3);
        for label in ["Prev Conflict", "Next Conflict", "A", "B", "C"] {
            assert!(harness.get_by_label(label).accesskit_node().is_disabled(), "{label}");
        }
    }

    #[test]
    fn run_command_does_what_the_menu_item_does_and_ignores_a_disabled_command() {
        let (mut app, _host, ctx) = app_with_session();
        let shown = app.view().show_minimap;
        app.run_command(&ctx, UiCommand::ToggleMinimap);
        assert_eq!(app.view().show_minimap, !shown);
        assert_eq!(app.command_state(UiCommand::ToggleMinimap).checked, Some(!shown));
        assert!(!app.command_state(UiCommand::CloseTab).enabled, "the last tab stays open");
        app.run_command(&ctx, UiCommand::CloseTab);
        assert!(!app.close_tab_requested);
        app.run_command(&ctx, UiCommand::About);
        assert!(matches!(app.updater.update_window, Some(UpdateWindow::About)));
    }

    #[test]
    fn the_palette_runs_the_typed_command_and_closes() {
        let (mut app, _host, _ctx) = app_with_session();
        let shown = app.view().show_minimap;
        app.palette = Some(PaletteState::default());
        let mut harness = egui_kittest::Harness::builder().with_size(egui::vec2(900.0, 700.0)).build_ui_state(
            |ui, app: &mut KdiffApp| {
                let ctx = ui.ctx().clone();
                app.show_palette(&ctx, egui::pos2(450.0, 20.0));
            },
            app,
        );
        harness.run_steps(3);
        harness.event(egui::Event::Text("minimap".to_string()));
        harness.run_steps(2);
        harness.key_press(Key::Enter);
        harness.run_steps(2);
        assert_eq!(harness.state().view().show_minimap, !shown);
        assert!(harness.state().palette.is_none());
    }

    #[test]
    fn the_menus_are_built_from_the_command_table() {
        use egui_kittest::kittest::{NodeT, Queryable};

        let (app, _host, _ctx) = app_with_session();
        let mut harness = egui_kittest::Harness::builder().with_size(egui::vec2(900.0, 700.0)).build_ui_state(|ui, app: &mut KdiffApp| app.show_menu(ui), app);
        harness.run_steps(3);
        harness.get_by_label("Merge").click();
        harness.run_steps(2);
        for label in ["Choose A Here", "Choose B Everywhere", "Next Conflict (All Tabs)", "Apply Alignments", "Void Space"] {
            harness.get_by_label_contains(label);
        }
        assert_eq!(harness.query_all_by_label_contains("Next Conflict").count(), 2);
        assert!(harness.get_by_label_contains("Apply Alignments").accesskit_node().is_disabled(), "there are no marks to apply");
    }

    #[test]
    fn the_help_menu_opens_keyboard_shortcuts() {
        use egui_kittest::kittest::Queryable;

        let (app, _host, _ctx) = app_with_session();
        let mut harness = egui_kittest::Harness::builder().with_size(egui::vec2(900.0, 700.0)).build_ui_state(|ui, app: &mut KdiffApp| app.show_menu(ui), app);
        harness.run_steps(3);
        harness.get_by_label("Help").click();
        harness.run_steps(2);
        harness.get_by_label_contains("Keyboard Shortcuts...").click();
        harness.run_steps(2);
        assert!(harness.state().shortcuts_dialog.is_some());
    }

    #[test]
    fn ctrl_j_opens_heuristics_alignment_with_the_saved_options_and_asks_for_matches() {
        let (mut app, host, ctx) = app_with_session();
        app.config.heuristics.types = true;
        app.config.heuristics.signature_similarity = 90;
        press(&mut app, &ctx, Key::J, Modifiers::COMMAND);
        assert!(app.tab.heuristics.is_some());
        let language = app.tab.language.current().name().to_string();
        let options = HeuristicOptions {
            types: true,
            signature_similarity: 90,
            ..HeuristicOptions::default()
        };
        assert_eq!(sent(app, host), [Command::ProposeHeuristicAlignments { language, options, within: None, model: AiModel::default() }]);
    }

    fn applied(document: Document, number: u32, lines: std::ops::Range<usize>) -> kdiff4_protocol::AlignmentMark {
        kdiff4_protocol::AlignmentMark {
            status: kdiff4_protocol::MarkStatus::Applied,
            ..mark(document, number, lines)
        }
    }

    fn caret_at(app: &mut KdiffApp, document: Document, line: usize) {
        app.tab.panes.set_caret(document, Cursor::at(Position { line, column: 0 }), None);
    }

    #[test]
    fn ctrl_alt_j_needs_the_caret_inside_an_applied_alignment() {
        let (mut app, _host, ctx) = app_with_session();
        let hint = "Put the caret inside an applied alignment to align inside it";
        press(&mut app, &ctx, Key::J, Modifiers::COMMAND.plus(Modifiers::ALT));
        assert!(app.tab.heuristics.is_none());
        assert_eq!(app.tab.status.as_ref().map(|status| (status.text.as_str(), status.is_error)), Some((hint, true)));
        app.tab.status = None;
        set_marks(&mut app, vec![mark(Document::A, 1, 0..2), mark(Document::B, 1, 0..2)], true);
        caret_at(&mut app, Document::A, 1);
        press(&mut app, &ctx, Key::J, Modifiers::COMMAND.plus(Modifiers::ALT));
        assert!(app.tab.heuristics.is_none(), "a pending alignment does not count");
        assert_eq!(app.tab.status.as_ref().map(|status| status.text.as_str()), Some(hint));
        app.tab.status = None;
        set_marks(&mut app, vec![applied(Document::A, 1, 0..1), applied(Document::B, 1, 0..1)], false);
        caret_at(&mut app, Document::A, 1);
        press(&mut app, &ctx, Key::J, Modifiers::COMMAND.plus(Modifiers::ALT));
        assert!(app.tab.heuristics.is_none(), "the caret is outside it");
        assert_eq!(app.tab.status.as_ref().map(|status| status.text.as_str()), Some(hint));
    }

    #[test]
    fn ctrl_alt_j_opens_the_window_inside_the_innermost_alignment_and_sends_it_with_both_commands() {
        let (mut app, host, ctx) = app_with_session();
        let marks = vec![applied(Document::A, 1, 0..10), applied(Document::B, 1, 0..10), applied(Document::A, 2, 2..5), applied(Document::B, 2, 3..6)];
        set_marks(&mut app, marks, false);
        caret_at(&mut app, Document::B, 4);
        press(&mut app, &ctx, Key::J, Modifiers::COMMAND.plus(Modifiers::ALT));
        assert_eq!(app.tab.heuristics.as_ref().and_then(|dialog| dialog.within()), Some(2));
        app.apply_heuristics(vec![vec![2..3, 3..4]], Some(2), false);
        let language = app.tab.language.current().name().to_string();
        let options = HeuristicOptions::default();
        assert_eq!(
            sent(app, host),
            [
                Command::ProposeHeuristicAlignments { language, options, within: Some(2), model: AiModel::default() },
                Command::ApplyHeuristicAlignments { alignments: vec![vec![2..3, 3..4]], confirmed: false, within: Some(2) }
            ]
        );
    }

    #[test]
    fn the_innermost_alignment_is_the_smallest_part_and_of_equal_parts_the_deepest() {
        let alignments = |marks: Vec<kdiff4_protocol::AlignmentMark>| kdiff4_protocol::Alignments { marks, ..Default::default() };
        let pair = |number: u32, a: std::ops::Range<usize>, b: std::ops::Range<usize>| [applied(Document::A, number, a), applied(Document::B, number, b)];
        let nested: Vec<_> = [pair(1, 0..10, 0..10), pair(2, 2..8, 2..8), pair(3, 3..4, 3..4)].into_iter().flatten().collect();
        assert_eq!(innermost_applied_alignment(&alignments(nested.clone()), Document::A, 3, 2), Some(3));
        assert_eq!(innermost_applied_alignment(&alignments(nested.clone()), Document::A, 5, 2), Some(2));
        assert_eq!(innermost_applied_alignment(&alignments(nested.clone()), Document::A, 9, 2), Some(1));
        assert_eq!(innermost_applied_alignment(&alignments(nested.clone()), Document::A, 10, 2), None);
        assert_eq!(innermost_applied_alignment(&alignments(nested), Document::D, 3, 2), None);
        let equal_in_a: Vec<_> = [pair(1, 0..6, 0..9), pair(2, 0..6, 2..4)].into_iter().flatten().collect();
        assert_eq!(innermost_applied_alignment(&alignments(equal_in_a.clone()), Document::A, 1, 2), Some(2));
        let mut one_document = equal_in_a;
        one_document.retain(|mark| !(mark.number == 2 && mark.document == Document::B));
        assert_eq!(innermost_applied_alignment(&alignments(one_document), Document::A, 1, 2), Some(1), "an alignment a document lacks is not complete");
    }

    #[test]
    fn a_heuristic_proposal_fills_the_window_only_when_it_answers_the_window() {
        let (mut app, _host, ctx) = app_with_session();
        press(&mut app, &ctx, Key::J, Modifiers::COMMAND);
        let id = app.tab.pending.iter().find(|(_, kind)| **kind == Pending::HeuristicPropose).map(|(id, _)| id.clone()).unwrap();
        let proposal = |cause| kdiff4_protocol::HeuristicProposal {
            cause,
            matches: vec![kdiff4_protocol::HeuristicMatch {
                kind: kdiff4_protocol::EntityKind::Function,
                names: vec![Some("f".to_string()), Some("f".to_string())],
                parts: vec![0..1, 1..2],
                stage: kdiff4_protocol::MatchStage::Signature,
                parent: None,
                moved: false,
            }],
            found: vec![1, 1],
            blocked: 0,
            ai_notice: None,
        };
        app.handle_message(&ctx, HostMessage::Event(Event::HeuristicProposal(proposal(Some(RequestId(id.0 + 100))))));
        assert!(app.tab.heuristics.as_ref().unwrap().checked_parts().is_empty());
        app.handle_message(&ctx, HostMessage::Event(Event::HeuristicProposal(proposal(Some(id)))));
        assert_eq!(app.tab.heuristics.as_ref().unwrap().checked_parts(), vec![vec![0..1, 1..2]]);
    }

    fn inset_choice() -> InsetChoice {
        let option = |slot, above, below, moved: &[Document]| kdiff4_protocol::InsetOption {
            slot,
            above,
            below,
            moved: moved.to_vec(),
        };
        InsetChoice {
            number: 2,
            current: 0,
            options: vec![option(0, None, Some(1), &[Document::A]), option(1, Some(1), None, &[Document::B])],
        }
    }

    fn deliver_marks(app: &mut KdiffApp, ctx: &egui::Context, alignments: kdiff4_protocol::Alignments) {
        let revision = app.tab.mirror.as_ref().unwrap().revision();
        let delta = kdiff4_protocol::Delta {
            revision: kdiff4_protocol::Revision(revision.0 + 1),
            cause: None,
            change: Change::AlignmentsChanged(alignments),
        };
        app.handle_message(ctx, HostMessage::Event(Event::Delta(delta)));
    }

    #[test]
    fn a_mark_that_completes_an_inset_asks_where_to_show_it() {
        let (mut app, host, ctx) = app_with_session();
        let asking = kdiff4_protocol::Alignments {
            insets: vec![inset_choice()],
            ask: Some(2),
            ..Default::default()
        };
        deliver_marks(&mut app, &ctx, asking);
        assert_eq!(app.tab.inset_prompt.as_ref().map(|choice| choice.number), Some(2));
        deliver_marks(&mut app, &ctx, kdiff4_protocol::Alignments::default());
        assert!(app.tab.inset_prompt.is_some(), "only the user's answer closes the question");
        drop(sent(app, host));
    }

    #[test]
    fn marks_that_complete_nothing_ask_nothing() {
        let (mut app, host, ctx) = app_with_session();
        let quiet = kdiff4_protocol::Alignments {
            insets: vec![inset_choice()],
            ..Default::default()
        };
        deliver_marks(&mut app, &ctx, quiet);
        assert!(app.tab.inset_prompt.is_none());
        drop(sent(app, host));
    }

    #[test]
    fn choosing_another_place_sends_it_and_keeping_the_suggestion_sends_nothing() {
        let (mut app, host, _ctx) = app_with_session();
        app.tab.inset_prompt = Some(inset_choice());
        app.answer_inset_prompt(InsetAnswer::Place(1));
        assert!(app.tab.inset_prompt.is_none());
        app.tab.inset_prompt = Some(inset_choice());
        app.answer_inset_prompt(InsetAnswer::Keep);
        assert!(app.tab.inset_prompt.is_none());
        app.answer_inset_prompt(InsetAnswer::Place(0));
        assert_eq!(sent(app, host), [Command::PlaceAlignment { number: 2, slot: 1 }]);
    }

    #[test]
    fn placing_an_alignment_from_the_menu_sends_the_command() {
        let (mut app, host, ctx) = app_with_session();
        app.handle_pane_action(&ctx, PaneAction::PlaceAlignment(3, 0));
        assert_eq!(sent(app, host), [Command::PlaceAlignment { number: 3, slot: 0 }]);
    }

    #[test]
    fn ctrl_shift_y_clears_the_marks_and_is_not_apply() {
        let (mut app, host, ctx) = app_with_session();
        press(&mut app, &ctx, Key::Y, Modifiers::COMMAND.plus(Modifiers::SHIFT));
        set_marks(&mut app, vec![mark(Document::A, 1, 0..1)], true);
        press(&mut app, &ctx, Key::Y, Modifiers::COMMAND.plus(Modifiers::SHIFT));
        assert_eq!(sent(app, host), [Command::ClearAlignmentMarks]);
    }

    #[test]
    fn alt_and_ctrl_navigate_between_differences_and_conflicts() {
        for modifiers in [Modifiers::ALT, Modifiers::COMMAND] {
            let (mut app, host, ctx) = app_with_session();
            press(&mut app, &ctx, Key::ArrowUp, modifiers);
            press(&mut app, &ctx, Key::ArrowDown, modifiers);
            press(&mut app, &ctx, Key::PageUp, modifiers);
            press(&mut app, &ctx, Key::PageDown, modifiers);
            let destinations: Vec<_> = sent(app, host)
                .into_iter()
                .map(|command| match command {
                    Command::Navigate { to, .. } => to,
                    other => panic!("Expected navigation, got {other:?}"),
                })
                .collect();
            assert_eq!(destinations, [Navigation::PreviousDifference, Navigation::NextDifference, Navigation::PreviousConflict, Navigation::NextConflict]);
        }
    }


    #[test]
    fn navigation_asks_for_alignment_stops_as_configured() {
        let (mut app, host, ctx) = app_with_session();
        app.navigate(Navigation::NextDifference);
        let view = ViewConfig {
            alignment_stops: false,
            ..ViewConfig::default()
        };
        app.apply_view(&ctx, &view);
        app.navigate(Navigation::NextDifference);
        let stops: Vec<bool> = sent(app, host)
            .into_iter()
            .filter_map(|command| match command {
                Command::Navigate { include_alignments, .. } => Some(include_alignments),
                _ => None,
            })
            .collect();
        assert_eq!(stops, [true, false]);
    }

    #[test]
    fn agreeing_to_the_download_loads_the_model_and_repeats_what_needed_it() {
        let (mut app, host, _ctx) = app_with_session();
        app.toggle_ai();
        app.download_ai_and_resolve(Some(0));
        let model = AiModel::default();
        let commands = sent(app, host);
        assert_eq!(commands[0], Command::LoadAi { model, download: false });
        assert_eq!(commands[1], Command::LoadAi { model, download: true });
        assert!(matches!(commands[2], Command::ResolveConflictWithAi { region: 0, .. }));
        assert_eq!(commands.len(), 3);
    }

    #[test]
    fn ctrl_4_resolves_the_conflict_with_the_caret_with_ai() {
        let (mut app, host, ctx) = app_on_a_conflict_marker();
        press(&mut app, &ctx, Key::Num4, Modifiers::COMMAND);
        assert!(app.tab.pending.values().any(|kind| *kind == Pending::AiResolve(Some(0))));
        let language = app.tab.language.current().name().to_string();
        let base = kdiff4_protocol::Revision(1);
        assert_eq!(sent(app, host), [Command::ResolveConflictWithAi { base, region: 0, language, model: AiModel::Qwen7B }]);
    }

    #[test]
    fn ctrl_4_does_nothing_without_an_output() {
        let (mut app, host, ctx) = app_with_session();
        let mut snapshot = resolved_snapshot();
        snapshot.output = None;
        snapshot.merge.clear();
        app.tab.mirror = Some(Mirror::from_snapshot(snapshot, false));
        press(&mut app, &ctx, Key::Num4, Modifiers::COMMAND);
        assert_eq!(sent(app, host), []);
    }

    #[test]
    fn resolving_all_conflicts_with_ai_needs_an_unresolved_one() {
        let (mut app, host, ctx) = app_with_session();
        app.run_command(&ctx, UiCommand::ResolveAllWithAi);
        assert_eq!(sent(app, host), []);
        let (mut app, host, ctx) = app_on_a_conflict_marker();
        app.run_command(&ctx, UiCommand::ResolveAllWithAi);
        assert!(matches!(sent(app, host).as_slice(), [Command::ResolveAllConflictsWithAi { model: AiModel::Qwen7B, .. }]));
    }

    fn ai_loaded(model: AiModel) -> AiStatus {
        AiStatus { state: AiState::Loaded { model, device: Some(AiDevice::Gpu) }, error: None }
    }

    #[test]
    fn a_model_picked_while_the_settings_dialog_is_open_stays_after_it_closes() {
        for action in [SettingsAction::Ok, SettingsAction::Cancel] {
            let (mut app, _host, ctx) = app_with_session();
            app.open_settings(&ctx);
            app.select_ai_model(AiModel::Qwen14B);
            assert_eq!(app.settings.as_ref().unwrap().draft().ai_model, AiModel::Qwen14B);
            app.close_settings(&ctx, action);
            assert_eq!(app.config.view.ai_model, AiModel::Qwen14B);
            assert_eq!(app.view().ai_model, AiModel::Qwen14B);
        }
    }

    #[test]
    fn the_ai_button_loads_and_unloads_the_model_and_its_menu_switches_it() {
        use egui_kittest::kittest::Queryable;

        let (app, host, ctx) = app_with_session();
        let mut harness = egui_kittest::Harness::builder().with_size(egui::vec2(900.0, 700.0)).build_ui_state(|ui, app: &mut KdiffApp| app.show_menu(ui), app);
        harness.run_steps(3);
        harness.get_by_label("Qwen2.5-Coder 7B: off").click();
        harness.run_steps(2);
        harness.state_mut().handle_message(&ctx, HostMessage::Event(Event::AiStatus(ai_loaded(AiModel::Qwen7B))));
        harness.run_steps(2);
        harness.get_by_label("Qwen2.5-Coder 7B: loaded").click_secondary();
        harness.run_steps(2);
        harness.get_by_label("Qwen2.5-Coder 7B (default)");
        harness.get_by_label("Qwen2.5-Coder 14B").click();
        harness.run_steps(2);
        assert_eq!(harness.state().config.view.ai_model, AiModel::Qwen14B);
        harness.state_mut().handle_message(&ctx, HostMessage::Event(Event::AiStatus(ai_loaded(AiModel::Qwen14B))));
        harness.run_steps(2);
        harness.get_by_label("Qwen2.5-Coder 14B: loaded").click();
        harness.run_steps(2);
        drop(harness);
        let commands: Vec<Command> = std::iter::from_fn(|| host.recv()).map(|request| request.command).collect();
        assert_eq!(
            commands,
            [Command::LoadAi { model: AiModel::Qwen7B, download: false }, Command::LoadAi { model: AiModel::Qwen14B, download: false }, Command::UnloadAi]
        );
    }

    #[test]
    fn the_ai_indicator_is_red_then_orange_then_green() {
        let loading = AiState::Loading { model: AiModel::Qwen7B, phase: "Loading".to_string(), done: 0, total: 0 };
        for dark in [false, true] {
            let color = |state: &AiState| ai_indicator_color(state, dark);
            let (red, orange, green) = (color(&AiState::Unloaded), color(&loading), color(&ai_loaded(AiModel::Qwen7B).state));
            assert!(red.r() > 2 * red.g() && red.r() > 2 * red.b());
            assert!(orange.r() > orange.g() && orange.g() > 2 * orange.b());
            assert!(green.g() > 2 * green.r() && green.g() > 2 * green.b());
        }
    }

    #[test]
    fn closing_heuristics_alignment_while_it_searches_cancels_the_search() {
        for answered in [false, true] {
            let (mut app, host, ctx) = app_with_session();
            app.config.heuristics.use_ai = true;
            press(&mut app, &ctx, Key::J, Modifiers::COMMAND);
            if answered {
                app.tab.heuristics.as_mut().unwrap().set_error("no".to_string());
            }
            let events = vec![egui::Event::Key { key: Key::Escape, physical_key: None, pressed: true, repeat: false, modifiers: Modifiers::NONE }];
            ctx.run_pass(egui::RawInput::default(), |ctx| app.show_heuristics(ctx)).drop_without_applying_deltas();
            ctx.run_pass(egui::RawInput { events, ..Default::default() }, |ctx| app.show_heuristics(ctx)).drop_without_applying_deltas();
            assert!(app.tab.heuristics.is_none());
            assert_eq!(sent(app, host).contains(&Command::Cancel), !answered);
        }
    }

    #[test]
    fn the_ai_tooltip_says_where_the_model_runs() {
        let tooltip = |device| ai_status_tooltip(AiModel::Qwen7B, &AiStatus { state: AiState::Loaded { model: AiModel::Qwen7B, device }, error: None });
        assert!(tooltip(Some(AiDevice::Gpu)).contains("is loaded in VRAM."));
        assert!(tooltip(Some(AiDevice::Split { gpu_layers: 20, total_layers: 29 })).contains("only 20 of its 29 layers fit into VRAM"));
        assert!(tooltip(Some(AiDevice::Cpu)).contains("on the CPU, which is slow"));
        assert!(!tooltip(None).contains("VRAM"));
    }

    #[test]
    fn changing_the_ai_model_in_settings_reloads_only_when_active() {
        use egui_kittest::kittest::Queryable;

        for loaded in [false, true] {
            let (mut app, host, ctx) = app_with_session();
            if loaded {
                app.ai_status = ai_loaded(AiModel::Qwen7B);
            }
            app.open_settings(&ctx);
            let mut harness = egui_kittest::Harness::builder().with_size(egui::vec2(900.0, 700.0)).build_ui_state(
                |ui, app: &mut KdiffApp| {
                    if let Some(dialog) = app.settings.as_mut() {
                        dialog.show(ui, None);
                    }
                },
                app,
            );
            harness.run_steps(2);
            harness.get_by_label("AI").click();
            harness.run_steps(2);
            harness.get_by_label("Qwen2.5-Coder 14B (~9.0 GB)").click();
            harness.run_steps(2);
            harness.state_mut().close_settings(&ctx, SettingsAction::Ok);
            drop(harness);
            let commands: Vec<Command> = std::iter::from_fn(|| host.recv()).map(|request| request.command).collect();
            let expected = if loaded { vec![Command::LoadAi { model: AiModel::Qwen14B, download: false }] } else { vec![] };
            assert_eq!(commands, expected);
        }
    }

    #[test]
    fn the_ai_button_shows_the_loaded_model_even_when_settings_select_another() {
        use egui_kittest::kittest::Queryable;

        let (mut app, _host, _ctx) = app_with_session();
        app.config.view.ai_model = AiModel::Qwen14B;
        app.ai_status = ai_loaded(AiModel::Qwen7B);
        let mut harness = egui_kittest::Harness::builder().with_size(egui::vec2(900.0, 700.0)).build_ui_state(|ui, app: &mut KdiffApp| app.show_menu(ui), app);
        harness.run_steps(3);
        harness.get_by_label("Qwen2.5-Coder 7B: loaded");
    }

    #[test]
    fn single_region_ai_resolve_focuses_the_widened_region() {
        use kdiff4_protocol::{Choice, RegionMerge};

        let (mut app, _host, ctx) = app_with_session();
        let mut snapshot = resolved_snapshot();
        let joined = kdiff4_protocol::engine::Region {
            hunks: vec![0..2, 0..2],
            status: snapshot.comparison.regions[0].status.clone(),
            rows: snapshot.comparison.regions.iter().flat_map(|region| region.rows.clone()).collect(),
        };
        snapshot.merge = vec![
            RegionMerge { choice: Choice::Hunks(vec![Document::A]), edited: false, ai_resolved: false, output_lines: 1 },
            RegionMerge { choice: Choice::Unresolved, edited: false, ai_resolved: false, output_lines: 0 },
        ];
        snapshot.output.as_mut().unwrap().text = "a\n".to_string();
        app.tab.mirror = Some(Mirror::from_snapshot(snapshot, false));
        let id = RequestId(99);
        app.tab.pending.insert(id.clone(), Pending::AiResolve(Some(1)));
        let delta = kdiff4_protocol::Delta {
            revision: kdiff4_protocol::Revision(2),
            cause: Some(id.clone()),
            change: Change::OutputEdited {
                range: 0..2,
                text: "ai\n".to_string(),
                modified: true,
                merge: kdiff4_protocol::MergeUpdate {
                    at: 0,
                    removed: 2,
                    regions: vec![joined],
                    merge: vec![RegionMerge { choice: Choice::Unresolved, edited: false, ai_resolved: true, output_lines: 1 }],
                },
            },
        };
        app.handle_message(&ctx, HostMessage::Event(Event::Delta(delta)));
        app.handle_response(&ctx, id, Ok(()));
        assert_eq!(app.tab.panes.caret, Some((Document::D, Cursor::at(at(0, 0)))));
        assert_eq!(app.caret_region(), Some(0));
    }

    #[test]
    fn the_status_says_when_alignments_wait_for_apply() {
        let (mut app, host, ctx) = app_with_session();
        set_marks(&mut app, vec![mark(Document::A, 1, 0..1)], true);
        let id = app.send(Command::ClearAlignmentMarks, Pending::AlignmentEdit).unwrap();
        app.handle_response(&ctx, id, Ok(()));
        assert_eq!(app.tab.status.as_ref().map(|status| status.text.as_str()), Some(ALIGNMENTS_CHANGED_HINT));
        set_marks(&mut app, vec![mark(Document::A, 1, 0..1)], false);
        let id = app.send(Command::ClearAlignmentMarks, Pending::AlignmentEdit).unwrap();
        app.handle_response(&ctx, id, Ok(()));
        assert!(app.tab.status.is_none());
        let id = app
            .send(
                Command::MarkAlignment {
                    document: Document::A,
                    lines: 5..6,
                },
                Pending::AlignmentEdit,
            )
            .unwrap();
        app.handle_response(
            &ctx,
            id,
            Err(kdiff4_protocol::ProtocolError {
                kind: ErrorKind::InvalidRequest,
                message: "no".to_string(),
            }),
        );
        assert!(app.tab.status.as_ref().is_some_and(|status| status.is_error && status.text.contains("no")));
        drop(sent(app, host));
    }

    #[test]
    fn choosing_a_hunk_moves_keyboard_focus_to_its_first_output_line() {
        use kdiff4_protocol::{Choice, Delta, MergeUpdate, RegionMerge, Revision};
        let (mut app, host, ctx) = app_with_session();
        app.tab.panes.set_hidden_caret(Document::A, Cursor::at(Position { line: 0, column: 1 }), None);
        app.tab.panes.strip_focused = true;
        app.choose_current(Document::A);
        let request = host.recv().unwrap();
        let region = resolved_snapshot().comparison.regions[0].clone();
        app.handle_message(&ctx, HostMessage::Event(Event::Delta(Delta {
            revision: Revision(2),
            cause: Some(request.id),
            change: Change::OutputEdited {
                range: 0..2,
                text: "b\na\n".to_string(),
                modified: true,
                merge: MergeUpdate {
                    at: 0,
                    removed: 1,
                    regions: vec![region],
                    merge: vec![RegionMerge {
                        choice: Choice::Hunks(vec![Document::B, Document::A]),
                        edited: false,
                        ai_resolved: false,
                        output_lines: 2,
                    }],
                },
            },
        })));
        let caret = app.tab.panes.visible_caret(Document::D).unwrap();
        assert_eq!(caret.cursor, Cursor::at(Position { line: 0, column: 0 }));
        assert_eq!(caret.void_row, None);
        assert!(!app.tab.panes.strip_focused);
        assert!(app.tab.panes.reveal_caret);
    }


    #[test]
    fn caret_stays_in_a_region_that_loses_its_lines() {
        use kdiff4_protocol::engine::{HunkChange, Region, RegionStatus, Row};
        use kdiff4_protocol::{Choice, Delta, MergeUpdate, RegionMerge, Revision};
        let mut mirror = resolved_mirror();
        let (cursor, void_row) = region_start_caret(&mirror, Document::D, 0).unwrap();
        assert_eq!(void_row, None);
        let region = Region {
            hunks: vec![0..1, 0..1],
            status: RegionStatus::Diff(HunkChange::Modified),
            rows: vec![Row { lines: vec![Some(0), Some(0)] }],
        };
        let update = MergeUpdate {
            at: 0,
            removed: 1,
            regions: vec![region],
            merge: vec![RegionMerge {
                choice: Choice::Unresolved,
                edited: false,
                ai_resolved: false,
                output_lines: 0,
            }],
        };
        assert_eq!(
            mirror.apply_delta(Delta {
                revision: Revision(2),
                cause: None,
                change: Change::OutputEdited {
                    range: 0..2,
                    text: String::new(),
                    modified: true,
                    merge: update
                }
            }),
            DeltaOutcome::Applied
        );
        let rows = rows_of(&mirror, Document::D).unwrap();
        assert_eq!(
            rows.region_of_row(text_view::caret_row(rows, Caret { cursor, void_row })),
            Some(1),
            "the old caret now points into the region below"
        );
        let (cursor, void_row) = region_start_caret(&mirror, Document::D, 0).unwrap();
        assert!(void_row.is_some());
        assert_eq!(rows.region_of_row(text_view::caret_row(rows, Caret { cursor, void_row })), Some(0));
    }

    #[test]
    fn caret_keys_map_to_motions() {
        assert_eq!(motion_for(Key::ArrowLeft, Modifiers::NONE, 10), Some(Motion::Left));
        assert_eq!(motion_for(Key::Home, Modifiers::NONE, 10), Some(Motion::LineStart));
        assert_eq!(motion_for(Key::Home, Modifiers::COMMAND, 10), Some(Motion::DocumentStart));
        assert_eq!(motion_for(Key::End, Modifiers::COMMAND, 10), Some(Motion::DocumentEnd));
        assert_eq!(motion_for(Key::PageDown, Modifiers::NONE, 7), Some(Motion::PageDown(7)));
        assert_eq!(motion_for(Key::A, Modifiers::NONE, 7), None);
        assert_eq!(motion_for(Key::ArrowLeft, Modifiers::COMMAND, 7), Some(Motion::WordLeft));
        assert_eq!(motion_for(Key::ArrowRight, Modifiers::COMMAND.plus(Modifiers::SHIFT), 7), Some(Motion::WordRight));
    }

    #[test]
    fn strip_edits_never_change_the_lines() {
        let ranges = [0..2, 3..5];
        let lines = Lines { text: "ab\ncd", ranges: &ranges };
        let at = |line, column| Cursor::at(Position { line, column });
        let insert = |text: &str| EditKey::Insert(text.to_string());
        assert!(!changes_line_structure(lines, at(0, 1), false, &insert("x")));
        assert!(changes_line_structure(lines, at(0, 1), false, &insert("x\ny")));
        assert!(changes_line_structure(lines, at(0, 1), false, &EditKey::Newline));
        assert!(changes_line_structure(lines, at(1, 0), false, &EditKey::Backspace));
        assert!(!changes_line_structure(lines, at(1, 1), false, &EditKey::Backspace));
        assert!(changes_line_structure(lines, at(0, 2), false, &EditKey::Delete));
        assert!(!changes_line_structure(lines, at(0, 1), false, &EditKey::Delete));
        assert!(
            changes_line_structure(
                lines,
                Cursor {
                    anchor: Position { line: 0, column: 0 },
                    head: Position { line: 1, column: 0 }
                },
                false,
                &insert("x")
            ),
            "a selection over a line break"
        );
        assert!(!changes_line_structure(
            lines,
            Cursor {
                anchor: Position { line: 0, column: 0 },
                head: Position { line: 0, column: 2 }
            },
            false,
            &EditKey::Backspace
        ));
        assert!(!changes_line_structure(lines, at(1, 0), true, &insert("x")));
        assert!(
            changes_line_structure(lines, at(1, 0), true, &EditKey::Delete),
            "on a void the key would act on the line after it"
        );
    }

    #[test]
    fn plain_tab_replaces_the_output_selection_and_sends_the_edit() {
        for (mode, expected) in [(config::TabIndentation::Tabs, "\t"), (config::TabIndentation::Spaces, "   ")] {
            let (mut app, host, ctx) = app_with_session();
            app.config.view.tab_indentation = mode;
            app.config.view.tab_size = 3;
            app.apply_view(&ctx, &app.config.view.clone());
            app.tab.panes.set_caret(Document::D, Cursor { anchor: Position { line: 0, column: 1 }, head: Position::default() }, None);
            let events = vec![egui::Event::Key { key: Key::Tab, physical_key: Some(Key::Tab), pressed: true, repeat: false, modifiers: Modifiers::NONE }];
            ctx.run_pass(egui::RawInput { events, ..Default::default() }, |ctx| {
                app.keep_tab_in_output(ctx);
                let mut ui = egui::Ui::new(ctx.clone(), egui::Id::unique("tab_focus_test"), egui::UiBuilder::new());
                assert!(!ui.button("Toolbar button").has_focus());
                app.handle_pane_keys(ctx);
                assert!(!ctx.input(|input| input.key_pressed(Key::Tab)));
            })
                .drop_without_applying_deltas();
            assert_eq!(app.tab.mirror.as_ref().unwrap().output().unwrap().text, format!("{expected}\nx\n"));
            assert!(matches!(&sent(app, host)[..], [Command::EditOutput(edit)] if edit.range == (0..1) && edit.text == expected));
        }
    }


    fn press_tab_in_output(app: &mut KdiffApp, ctx: &egui::Context, modifiers: Modifiers) {
        let events = vec![egui::Event::Key { key: Key::Tab, physical_key: Some(Key::Tab), pressed: true, repeat: false, modifiers }];
        ctx.run_pass(egui::RawInput { events, ..Default::default() }, |ctx| {
            app.keep_tab_in_output(ctx);
            app.handle_pane_keys(ctx);
            assert!(!ctx.input(|input| input.key_pressed(Key::Tab)));
        })
            .drop_without_applying_deltas();
    }


    #[test]
    fn tab_indents_and_shift_tab_outdents_the_selected_output_lines() {
        let (mut app, host, ctx) = app_with_session();
        app.config.view.tab_indentation = config::TabIndentation::Tabs;
        app.apply_view(&ctx, &app.config.view.clone());
        let output_text = |app: &KdiffApp| app.tab.mirror.as_ref().unwrap().output().unwrap().text.clone();
        let original = output_text(&app);
        let indented: String = original
            .lines()
            .map(|line| format!("	{line}
"))
            .collect();
        let selection = Cursor { anchor: Position { line: 0, column: 0 }, head: Position { line: 1, column: 1 } };
        app.tab.panes.set_caret(Document::D, selection, None);
        press_tab_in_output(&mut app, &ctx, Modifiers::NONE);
        assert_eq!(output_text(&app), indented);
        assert_eq!(app.tab.panes.caret, Some((Document::D, Cursor { anchor: Position { line: 0, column: 0 }, head: Position { line: 1, column: 2 } })));
        press_tab_in_output(&mut app, &ctx, Modifiers::SHIFT);
        assert_eq!(output_text(&app), original);
        assert_eq!(app.tab.panes.caret, Some((Document::D, selection)));
        assert!(matches!(&sent(app, host)[..], [Command::EditOutput(_), Command::EditOutput(_)]));
    }


    #[test]
    fn tab_only_edits_with_the_output_caret_and_no_modifiers_but_shift() {
        let (mut app, host, ctx) = app_with_session();
        for (document, modifiers) in [(Document::A, Modifiers::NONE), (Document::A, Modifiers::SHIFT), (Document::D, Modifiers::CTRL), (Document::D, Modifiers::ALT)] {
            app.tab.panes.set_caret(document, Cursor::default(), None);
            let events = vec![egui::Event::Key { key: Key::Tab, physical_key: Some(Key::Tab), pressed: true, repeat: false, modifiers }];
            ctx.run_pass(egui::RawInput { events, ..Default::default() }, |ctx| {
                app.handle_pane_keys(ctx);
                assert!(ctx.input(|input| input.key_pressed(Key::Tab)));
            })
                .drop_without_applying_deltas();
        }
        assert!(sent(app, host).is_empty());
    }


    #[test]
    fn editing_keys_work_with_ctrl() {
        assert_eq!(edit_key_for(Key::Enter, Modifiers::NONE), Some(EditKey::Newline));
        assert_eq!(edit_key_for(Key::Backspace, Modifiers::SHIFT), Some(EditKey::Backspace));
        assert_eq!(edit_key_for(Key::Delete, Modifiers::NONE), Some(EditKey::Delete));
        assert_eq!(edit_key_for(Key::Enter, Modifiers::COMMAND), Some(EditKey::Newline));
        assert_eq!(edit_key_for(Key::Backspace, Modifiers::COMMAND), Some(EditKey::DeleteWordLeft));
        assert_eq!(edit_key_for(Key::Delete, Modifiers::COMMAND), Some(EditKey::DeleteWordRight));
        assert_eq!(edit_key_for(Key::Enter, Modifiers::ALT), None);
        assert_eq!(edit_key_for(Key::S, Modifiers::NONE), None);
    }

    /// Lines "ab" and "c" of A, with a void row between them.
    fn rows_with_a_void() -> rows::RowMap {
        use kdiff4_protocol::engine::{Comparison, HunkChange, Region, RegionStatus, Row};
        let region = |hunk: std::ops::Range<usize>, line: Option<usize>| Region {
            hunks: vec![hunk.clone(), hunk],
            status: RegionStatus::Diff(HunkChange::Unchanged),
            rows: vec![Row { lines: vec![line, line] }],
        };
        let comparison = Comparison {
            regions: vec![region(0..1, Some(0)), region(1..1, None), region(1..2, Some(1))],
        };
        rows::RowMap::for_source(&comparison, &[], 0, 2, None, None)
    }

    /// Gives the mirror the fold ranges of `document`, as the host's answer to `FindFoldRanges` does.
    fn give_fold_ranges(app: &mut KdiffApp, document: Document, ranges: Vec<std::ops::Range<usize>>) {
        let mirror = app.tab.mirror.as_mut().unwrap();
        let revision = mirror.revision();
        mirror.set_fold_ranges(kdiff4_protocol::FoldRanges {
            cause: None,
            revision,
            documents: vec![(document, ranges)],
        });
    }


    fn folded(app: &KdiffApp, document: Document) -> Vec<std::ops::Range<usize>> {
        app.tab.mirror.as_ref().unwrap().folds(document).folded().to_vec()
    }


    #[test]
    fn fold_ranges_are_asked_for_every_document_then_for_d_after_it_changed() {
        let (mut app, host, ctx) = app_with_session();
        let language = app.tab.language.current().name().to_string();
        app.request_fold_ranges();
        app.request_fold_ranges();
        let found = kdiff4_protocol::FoldRanges {
            cause: app.tab.folds.request.clone(),
            revision: app.tab.mirror.as_ref().unwrap().revision(),
            documents: vec![(Document::A, vec![0..2])],
        };
        app.handle_message(&ctx, HostMessage::Event(Event::FoldRanges(found)));
        assert_eq!(app.tab.mirror.as_ref().unwrap().folds(Document::A).range_at(0), Some(0..2));
        app.request_fold_ranges();
        app.tab.folds.output_stale = true;
        app.request_fold_ranges();
        let all = Command::FindFoldRanges {
            language: language.clone(),
            documents: Document::ALL.to_vec(),
        };
        let output = Command::FindFoldRanges { language, documents: vec![Document::D] };
        assert_eq!(sent(app, host), [all, output]);
    }


    #[test]
    fn syntax_highlights_are_asked_when_enabled_and_follow_toggle() {
        let (mut app, host, ctx) = app_with_session();
        let language = app.tab.language.current().name().to_string();
        assert_eq!(app.command_state(UiCommand::ToggleSyntaxHighlighting).checked, Some(true));
        app.request_syntax_highlights();
        app.request_syntax_highlights();
        let spans = kdiff4_protocol::LineSyntaxSpans {
            lines: vec![vec![kdiff4_protocol::SyntaxSpan { range: 0..2, kind: kdiff4_protocol::SyntaxKind::Keyword }]],
        };
        let found = kdiff4_protocol::SyntaxHighlights {
            cause: app.tab.syntax.request.clone(),
            revision: app.tab.mirror.as_ref().unwrap().revision(),
            documents: vec![(Document::A, spans.clone())],
        };
        app.handle_message(&ctx, HostMessage::Event(Event::SyntaxHighlights(found)));
        assert_eq!(app.tab.mirror.as_ref().unwrap().syntax_spans(Document::A), &spans);
        app.tab.syntax.output_stale = true;
        app.run_command(&ctx, UiCommand::ToggleSyntaxHighlighting);
        assert_eq!(app.command_state(UiCommand::ToggleSyntaxHighlighting).checked, Some(false));
        app.request_syntax_highlights();
        app.run_command(&ctx, UiCommand::ToggleSyntaxHighlighting);
        app.request_syntax_highlights();
        let all = Command::FindSyntaxHighlights {
            language: language.clone(),
            documents: Document::ALL.to_vec(),
        };
        let output = Command::FindSyntaxHighlights { language, documents: vec![Document::D] };
        assert_eq!(sent(app, host), [all, output]);
    }


    #[test]
    fn sticky_scopes_are_asked_when_enabled_and_follow_toggle_and_output_edits() {
        let (mut app, host, ctx) = app_with_session();
        let language = app.tab.language.current().name().to_string();
        assert_eq!(app.command_state(UiCommand::ToggleStickyHeaders).checked, Some(true));
        app.request_scopes();
        app.request_scopes();
        let found = kdiff4_protocol::Scopes {
            cause: app.tab.scopes.request.clone(),
            revision: app.tab.mirror.as_ref().unwrap().revision(),
            documents: vec![(Document::A, vec![0..2])],
        };
        app.handle_message(&ctx, HostMessage::Event(Event::Scopes(found)));
        assert_eq!(app.tab.mirror.as_ref().unwrap().scopes(Document::A).ranges(), [0..2]);
        app.tab.scopes.output_stale = true;
        app.run_command(&ctx, UiCommand::ToggleStickyHeaders);
        assert_eq!(app.command_state(UiCommand::ToggleStickyHeaders).checked, Some(false));
        app.request_scopes();
        app.run_command(&ctx, UiCommand::ToggleStickyHeaders);
        app.request_scopes();
        let all = Command::FindScopes {
            language: language.clone(),
            documents: Document::ALL.to_vec(),
        };
        let output = Command::FindScopes { language, documents: vec![Document::D] };
        assert_eq!(sent(app, host), [all, output]);
    }


    #[test]
    fn clicking_a_sticky_header_unfolds_moves_caret_and_queues_jump_line() {
        let (mut app, _host, ctx) = app_with_session();
        give_fold_ranges(&mut app, Document::A, vec![0..2]);
        app.tab.mirror.as_mut().unwrap().change_folds(Document::A, |folds| folds.fold(0..2));
        app.handle_pane_action(&ctx, PaneAction::JumpToLine { document: Document::A, line: 1, top_rows: 1 });
        assert!(folded(&app, Document::A).is_empty());
        assert_eq!(app.tab.panes.caret, Some((Document::A, Cursor::at(Position { line: 1, column: 0 }))));
        assert!(!app.tab.panes.reveal_caret);
        assert_eq!(app.tab.panes.jump_line, Some((Document::A, 1, 1)));
    }


    #[test]
    fn ctrl_minus_folds_around_the_caret_and_puts_it_before_the_ellipsis_and_ctrl_plus_unfolds() {
        let (mut app, _host, ctx) = app_with_session();
        give_fold_ranges(&mut app, Document::A, vec![0..2]);
        let at = |line, column| Position { line, column };
        app.tab.panes.set_caret(Document::A, Cursor::at(at(1, 1)), None);
        press(&mut app, &ctx, Key::Minus, Modifiers::COMMAND);
        assert_eq!(folded(&app, Document::A), [0..2]);
        assert_eq!(app.tab.panes.caret, Some((Document::A, Cursor::at(at(0, 1)))));
        press(&mut app, &ctx, Key::Plus, Modifiers::COMMAND);
        assert!(folded(&app, Document::A).is_empty());
    }


    #[test]
    fn ctrl_shift_minus_and_plus_fold_and_unfold_everything_in_the_pane_with_the_caret_only() {
        let (mut app, _host, ctx) = app_with_session();
        give_fold_ranges(&mut app, Document::A, vec![0..2]);
        give_fold_ranges(&mut app, Document::D, vec![0..2]);
        app.tab.panes.set_caret(Document::A, Cursor::at(Position { line: 0, column: 0 }), None);
        press(&mut app, &ctx, Key::Minus, Modifiers::COMMAND.plus(Modifiers::SHIFT));
        assert_eq!((folded(&app, Document::A), folded(&app, Document::D)), (vec![0..2], Vec::new()));
        press(&mut app, &ctx, Key::Plus, Modifiers::COMMAND.plus(Modifiers::SHIFT));
        assert!(folded(&app, Document::A).is_empty());
    }


    #[test]
    fn the_fold_button_folds_and_moves_a_caret_the_fold_would_hide_onto_its_header() {
        let (mut app, _host, ctx) = app_with_session();
        give_fold_ranges(&mut app, Document::A, vec![0..2]);
        let at = |line, column| Position { line, column };
        app.tab.panes.set_caret(Document::A, Cursor::at(at(1, 0)), None);
        app.handle_pane_action(&ctx, PaneAction::ToggleFold(Document::A, 0));
        assert_eq!(folded(&app, Document::A), [0..2]);
        assert_eq!(app.tab.panes.caret, Some((Document::A, Cursor::at(at(0, 1)))));
        app.handle_pane_action(&ctx, PaneAction::ToggleFold(Document::A, 0));
        assert!(folded(&app, Document::A).is_empty());
    }


    #[test]
    fn the_caret_entering_a_fold_unfolds_it_and_on_the_header_keeps_it() {
        let (mut app, _host, _ctx) = app_with_session();
        give_fold_ranges(&mut app, Document::A, vec![0..2]);
        app.tab.mirror.as_mut().unwrap().change_folds(Document::A, |folds| folds.fold(0..2));
        app.tab.panes.set_caret(Document::A, Cursor::at(Position { line: 0, column: 1 }), None);
        app.unfold_around_caret();
        assert_eq!(folded(&app, Document::A), [0..2]);
        app.tab.panes.set_caret(Document::A, Cursor::at(Position { line: 1, column: 0 }), None);
        app.unfold_around_caret();
        assert!(folded(&app, Document::A).is_empty());
    }


    #[test]
    fn a_jump_unfolds_the_folds_that_hide_its_region_in_every_pane() {
        let (mut app, _host, _ctx) = app_with_session();
        give_fold_ranges(&mut app, Document::A, vec![0..2]);
        give_fold_ranges(&mut app, Document::D, vec![0..2]);
        for document in [Document::A, Document::D] {
            app.tab.mirror.as_mut().unwrap().change_folds(document, |folds| folds.fold(0..2));
        }
        app.jump_to(0);
        assert_eq!((folded(&app, Document::A), folded(&app, Document::D)), (vec![0..2], vec![0..2]));
        app.jump_to(1);
        assert_eq!((folded(&app, Document::A), folded(&app, Document::D)), (Vec::new(), Vec::new()));
    }


    #[test]
    fn marking_a_folded_header_for_alignment_marks_every_line_of_the_fold() {
        let (mut app, host, _ctx) = app_with_session();
        give_fold_ranges(&mut app, Document::A, vec![0..2]);
        app.tab.mirror.as_mut().unwrap().change_folds(Document::A, |folds| folds.fold(0..2));
        app.tab.panes.set_caret(Document::A, Cursor::at(Position { line: 0, column: 0 }), None);
        app.mark_selected_lines();
        assert_eq!(sent(app, host), [Command::MarkAlignment { document: Document::A, lines: 0..2 }]);
    }


    #[test]
    fn a_selection_over_a_fold_takes_the_hidden_lines_so_copying_copies_them() {
        let text = "l0\nl1\nl2\nl3\n";
        let ranges = editing::editor_lines(text);
        let lines = Lines { text, ranges: &ranges };
        let map = rows::RowMap::from_rows((0..5).map(|line| rows::PaneRow { line: Some(line), ..Default::default() }).collect()).folded(&[0..3]);
        let start = Caret {
            cursor: Cursor::at(Position { line: 0, column: 0 }),
            void_row: None,
        };
        let (cursor, _) = move_by_rows(lines, Rows::Mapped(&map), start, Motion::Down, true);
        assert_eq!(cursor.head, Position { line: 3, column: 0 });
        assert_eq!(editing::selected_text(lines, cursor), "l0\nl1\nl2\n");
    }


    #[test]
    fn vertical_moves_stop_on_void_rows() {
        let map = rows_with_a_void();
        let rows = Rows::Mapped(&map);
        let ranges = [0..2, 3..4];
        let lines = Lines { text: "ab\nc", ranges: &ranges };
        let at = |line, column| Position { line, column };
        let start = Caret {
            cursor: Cursor::at(at(0, 2)),
            void_row: None,
        };
        let (cursor, void_row) = move_by_rows(lines, rows, start, Motion::Down, false);
        assert_eq!((cursor, void_row), (Cursor::at(at(1, 0)), Some(1)));
        let (cursor, void_row) = move_by_rows(lines, rows, Caret { cursor, void_row }, Motion::Down, false);
        assert_eq!((cursor, void_row), (Cursor::at(at(1, 0)), None));
        let (cursor, void_row) = move_by_rows(lines, rows, Caret { cursor, void_row }, Motion::PageUp(5), true);
        assert_eq!((cursor, void_row), (Cursor { anchor: at(1, 0), head: at(0, 0) }, None));
        let (cursor, void_row) = move_by_rows(
            lines,
            rows,
            Caret {
                cursor: Cursor::at(at(0, 1)),
                void_row: Some(1),
            },
            Motion::Right,
            false,
        );
        assert_eq!((cursor, void_row), (Cursor::at(at(0, 2)), None));
    }

    #[test]
    fn toolbar_buttons_fit_the_icon_beside_the_label() {
        let padding = egui::vec2(4.0, 1.0);
        let wide = toolbar_button_size(egui::vec2(60.0, 14.0), padding);
        assert_eq!(wide, egui::vec2(TOOLBAR_ICON_SIZE + TOOLBAR_ICON_GAP + 60.0 + 8.0, TOOLBAR_ICON_SIZE + 2.0));
        let tall = toolbar_button_size(egui::vec2(5.0, 24.0), padding);
        assert_eq!(tall, egui::vec2(TOOLBAR_ICON_SIZE + TOOLBAR_ICON_GAP + 5.0 + 8.0, 24.0 + 2.0));
    }

    #[test]
    fn toolbar_buttons_draw_a_brighter_background_with_the_icon_first() {
        use egui::epaint::Shape;

        for mode in [egui::Theme::Light, egui::Theme::Dark] {
            let harness = egui_kittest::Harness::builder().with_theme(mode).with_accessibility_check(false)
                .with_context_setup(egui_extras::install_image_loaders)
                .build_ui(|ui| { toolbar_toggle(ui, "Overview", false, true, icons::OVERVIEW); });
            let palette = theme::palette(mode);
            let shapes = &harness.output().shapes;
            let background = shapes.iter().find_map(|shape| match &shape.shape {
                Shape::Rect(rect) if rect.stroke.color == palette.pane_border => Some(rect),
                _ => None,
            }).unwrap();
            let icon = shapes.iter().find_map(|shape| match &shape.shape {
                Shape::Rect(rect) if rect.brush.is_some() => Some(rect.rect),
                _ => None,
            }).unwrap();
            let label = shapes.iter().find_map(|shape| match &shape.shape {
                Shape::Text(text) if text.galley.job.text == "Overview" => Some(egui::Rect::from_min_size(text.pos, text.galley.size())),
                _ => None,
            }).unwrap();
            assert_eq!(background.fill, theme::ui_accent(palette.window_bg));
            assert!(background.rect.contains_rect(icon.union(label)));
            assert!(icon.right() < label.left());
            assert_eq!(icon.center().y, label.center().y);
        }
    }


    /// What the status bar drew for a message in a window 500 wide: the selector's height and right edge, and the message's right edge.
    fn status_bar_layout(text: Option<&str>) -> (f32, f32, f32) {
        use egui_kittest::kittest::Queryable;
        let status = text.map(|text| Status {
            text: text.to_string(),
            is_error: false,
        });
        let mut harness = egui_kittest::Harness::builder().with_size(egui::vec2(500.0, 200.0)).build_ui(move |ui| {
            egui_extras::install_image_loaders(ui.ctx());
            theme::apply_style(ui.ctx(), &config::ViewConfig::default());
            status_bar(ui, status.as_ref(), 0, &Language::plain_text(), None, None, None, None, None);
        });
        harness.run();
        let selector = harness.get_by_label("Language of the documents").rect();
        let message = harness.get_by_label_contains(text.unwrap_or("Ready")).rect();
        (selector.height(), selector.right(), message.right())
    }

    #[test]
    fn messages_of_the_status_bar_and_errors_go_to_the_messages_list() {
        let (mut app, host, ctx) = app_with_session();
        app.clear_alignments();
        app.report_error("Cannot do it".to_string());
        app.undo_redo(&ctx, Command::Undo);
        let undo = app.tab.pending.keys().next().cloned().unwrap();
        app.handle_message(&ctx, HostMessage::Response(Response { id: undo, result: Ok(()) }));
        let save = app.send(Command::Save, Pending::Save).unwrap();
        app.handle_message(&ctx, HostMessage::Response(Response { id: save, result: Err(kdiff4_protocol::ProtocolError { kind: ErrorKind::Io, message: "disk full".to_string() }) }));
        let listed: Vec<(String, String, bool)> = app.messages.entries().map(|message| (message.tab.clone(), message.text.clone(), message.is_error)).collect();
        let expected = [("There are no alignment marks", false), ("Cannot do it", true), ("Cannot save: disk full", true)];
        assert_eq!(listed, expected.map(|(text, is_error)| ("A.txt".to_string(), text.to_string(), is_error)), "the answer to undo keeps the message and adds none");
        assert_eq!(app.messages.unseen_errors(), 2);
        drop(host);
    }

    #[test]
    fn settings_that_cannot_replace_a_broken_config_file_are_an_error_message() {
        let dir = std::env::temp_dir().join(format!("kdiff4-app-broken-config-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("gui.toml");
        let backup = dir.join("gui.toml.bak");
        std::fs::create_dir_all(backup.join("taken")).unwrap();
        std::fs::write(&path, "[recent\n").unwrap();
        let (mut app, _host, _ctx) = app_with_session();
        app.config_path = Some(path.clone());
        app.config_writable = false;

        app.save_config(false);
        assert_eq!(app.messages.entries().count(), 0);
        app.save_config(true);
        assert_eq!(app.messages.entries().filter(|message| message.is_error).count(), 1);
        assert!(!app.config_writable);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "[recent\n");

        std::fs::remove_dir_all(&backup).unwrap();
        app.save_config(true);
        assert!(app.config_writable);
        assert_eq!(std::fs::read_to_string(&backup).unwrap(), "[recent\n");
        assert!(config::load(&path).is_ok());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_failed_open_is_listed_under_the_tab_of_its_form() {
        let (mut app, _host, ctx) = app_with_session();
        app.tab.mirror = None;
        let open = app.send(Command::Open(OpenFiles::default()), Pending::Open).unwrap();
        app.handle_message(&ctx, HostMessage::Response(Response { id: open, result: Err(kdiff4_protocol::ProtocolError { kind: ErrorKind::Io, message: "no such file".to_string() }) }));
        assert_eq!(app.tab.error.as_deref(), Some("no such file"));
        let listed: Vec<(&str, &str, bool)> = app.messages.entries().map(|message| (message.tab.as_str(), message.text.as_str(), message.is_error)).collect();
        assert_eq!(listed, [("Open", "no such file", true)]);
    }

    #[test]
    fn the_messages_command_opens_the_window_which_marks_the_errors_seen() {
        let (mut app, _host, ctx) = app_with_session();
        app.report_error("Cannot do it".to_string());
        assert!(app.command_state(UiCommand::Messages).enabled);
        app.run_command(&ctx, UiCommand::Messages);
        assert!(app.messages_open && app.tab_switch_blocked());
        assert_eq!(app.messages.unseen_errors(), 1, "not seen until the window is shown");
        let mut output = ctx.run_ui(egui::RawInput::default(), |ui| app.show_messages(ui.ctx()));
        output.textures_delta.clear();
        assert_eq!(app.messages.unseen_errors(), 0);
        assert_eq!(app.messages.entries().count(), 1);
    }

    #[test]
    fn the_status_bar_counts_unseen_errors_and_a_click_asks_for_the_messages() {
        use egui_kittest::kittest::Queryable;
        for (label, unseen) in [("Saved", 0), ("2 errors", 2), ("Saved", 2)] {
            let mut harness = egui_kittest::Harness::builder().with_size(egui::vec2(500.0, 200.0)).build_ui_state(
                move |ui, clicked: &mut bool| {
                    egui_extras::install_image_loaders(ui.ctx());
                    let status = Status { text: "Saved".to_string(), is_error: false };
                    *clicked |= status_bar(ui, Some(&status), unseen, &Language::plain_text(), None, None, None, None, None).messages;
                },
                false,
            );
            harness.run();
            assert_eq!(harness.query_by_label("2 errors").is_some(), unseen == 2);
            assert!(!*harness.state());
            harness.get_by_label(label).click();
            harness.run();
            assert!(*harness.state(), "{label} with {unseen} unseen errors");
        }
    }

    #[test]
    fn the_status_bar_keeps_the_selector_at_the_right_and_cuts_long_messages() {
        let (height, selector_right, short_right) = status_bar_layout(None);
        assert!(selector_right > 450.0, "the selector sits at the right edge, not at {selector_right}");
        assert!(short_right < 100.0, "a short message stays at the left");
        let long = "A very long message that does not fit beside the language selector in a window five hundred pixels wide, so it has to be cut. ".repeat(3);
        let (long_height, long_selector_right, long_right) = status_bar_layout(Some(&long));
        assert_eq!(long_height, height, "the bar keeps its height");
        assert_eq!(long_selector_right, selector_right, "a long message doesn't move the selector");
        assert!(long_right <= selector_right - 100.0, "the message stops before the selector, not at {long_right}");
    }

    /// The status bar drawn in a window 500 wide with an output whose line ending style is `eol`.
    fn eol_status_bar(eol: EolChoice) -> egui_kittest::Harness<'static> {
        let mut harness = egui_kittest::Harness::builder().with_size(egui::vec2(500.0, 200.0)).build_ui(move |ui| {
            egui_extras::install_image_loaders(ui.ctx());
            theme::apply_style(ui.ctx(), &config::ViewConfig::default());
            status_bar(ui, None, 0, &Language::plain_text(), Some(&eol), None, None, None, None);
        });
        harness.run();
        harness
    }

    #[test]
    fn the_status_bar_shows_the_output_line_ending_left_of_the_language() {
        use egui_kittest::kittest::Queryable;
        let harness = eol_status_bar(EolChoice::Style(EolStyle::CrLf));
        let eol = harness.get_by_label(eol::SELECTOR_HINT).rect();
        let language = harness.get_by_label("Language of the documents").rect();
        assert!(eol.right() <= language.left(), "the line ending selector sits left of the language selector");
        assert!(language.left() - eol.right() < 20.0, "and right beside it, not {} away", language.left() - eol.right());
    }


    #[test]
    fn bottom_switches_fit_their_values_and_title_their_popups() {
        use egui_kittest::kittest::Queryable;

        let mut harness = egui_kittest::Harness::builder().with_size(egui::vec2(500.0, 240.0))
            .with_context_setup(egui_extras::install_image_loaders)
            .build_ui_state(|ui, eol| {
                let picks = status_bar(ui, None, 0, &Language::plain_text(), Some(eol), Some((Indentation { spaces: true, size: 4 }, false)), None, None, None);
                if let Some(picked) = picks.eol {
                    *eol = EolChoice::Style(picked);
                }
            }, EolChoice::Style(EolStyle::Lf));
        let eol = harness.get_by_value("LF").rect();
        let indentation = harness.get_by_value("4 spaces").rect();
        let language = harness.get_by_value("Plain text").rect();
        assert!(eol.width() < indentation.width() && indentation.width() < language.width() && language.width() < 150.0);
        assert_eq!(indentation.height(), eol.height());
        assert_eq!(language.height(), eol.height());

        harness.get_by_value("LF").click();
        harness.run();
        assert!(harness.get_by_label("Line Endings").rect().top() < harness.get_by_label("CRLF").rect().top());
        harness.get_by_label("CRLF").click();
        harness.run();
        assert_eq!(*harness.state(), EolChoice::Style(EolStyle::CrLf));
        assert_eq!(harness.get_by_value("CRLF").rect(), eol);
        assert!(harness.query_by_label("Line Endings").is_none());

        harness.get_by_value("Plain text").click();
        harness.run();
        assert!(harness.get_by_label("Language").rect().bottom() < language.top());
    }

    #[test]
    fn a_line_ending_conflict_is_named_in_the_status_bar() {
        use egui_kittest::kittest::Queryable;
        let harness = eol_status_bar(EolChoice::Conflict);
        harness.get_by_label(eol::CONFLICT_HINT);
    }


    #[test]
    fn a_diff_shows_the_place_of_the_current_difference_instead_of_conflicts() {
        use egui_kittest::kittest::Queryable;

        let (mut app, _host, _) = app_with_session();
        let mut snapshot = resolved_snapshot();
        snapshot.output = None;
        snapshot.merge.clear();
        app.tab.mirror = Some(Mirror::from_snapshot(snapshot.clone(), false));
        let total = app.tab.mirror.as_ref().unwrap().difference_counts().unwrap().total;
        assert!(total > 0);
        let mut harness = egui_kittest::Harness::builder().with_size(egui::vec2(500.0, 200.0))
            .with_context_setup(egui_extras::install_image_loaders)
            .build_ui_state(|ui, app: &mut KdiffApp| { app.show_status(ui); }, app);
        harness.get_by_label(&format!("- / {total}"));
        snapshot.current_region = Some(0);
        harness.state_mut().tab.mirror = Some(Mirror::from_snapshot(snapshot, false));
        harness.step();
        harness.get_by_label(&format!("1 / {total}"));
    }

    #[test]
    fn the_conflict_label_updates_its_count_and_color_with_the_merge() {
        use egui_kittest::kittest::Queryable;
        use kdiff4_protocol::{Choice, MergeUpdate, RegionMerge};

        let (mut app, _host, _) = app_with_session();
        let mut snapshot = resolved_snapshot();
        let region = snapshot.comparison.regions[0].clone();
        let resolved = snapshot.merge[0].clone();
        let unresolved = RegionMerge { choice: Choice::Unresolved, edited: false, ai_resolved: false, output_lines: 0 };
        snapshot.merge[0] = unresolved.clone();
        snapshot.output.as_mut().unwrap().text = "x\n".to_string();
        app.tab.mirror = Some(Mirror::from_snapshot(snapshot, false));
        let mut harness = egui_kittest::Harness::builder().with_size(egui::vec2(500.0, 200.0)).with_theme(egui::Theme::Light)
            .with_context_setup(egui_extras::install_image_loaders)
            .build_ui_state(|ui, app: &mut KdiffApp| { app.show_status(ui); }, app);
        let color = |harness: &egui_kittest::Harness<'_, KdiffApp>, label: &str| harness.output().shapes.iter().find_map(|shape| match &shape.shape {
            egui::epaint::Shape::Text(text) if text.galley.job.text == label => Some(text.galley.job.sections[0].format.color),
            _ => None,
        }).unwrap();
        let bounds = harness.get_by_label("1 / 1").rect();
        assert!(bounds.right() <= harness.get_by_value("4 tabs").rect().left());
        let red = color(&harness, "1 / 1");
        assert!(red.r() > red.g() && red.r() > red.b());
        apply_change(harness.state_mut(), Change::OutputEdited {
            range: 0..0,
            text: "b\n".to_string(),
            modified: true,
            merge: MergeUpdate { at: 0, removed: 1, regions: vec![region.clone()], merge: vec![resolved] },
        });
        harness.step();
        let green = color(&harness, "0 / 1");
        assert!(green.g() > green.r() && green.g() > green.b());
        apply_change(harness.state_mut(), Change::OutputEdited {
            range: 0..2,
            text: String::new(),
            modified: true,
            merge: MergeUpdate { at: 0, removed: 1, regions: vec![region], merge: vec![unresolved] },
        });
        harness.step();
        assert_eq!(color(&harness, "1 / 1"), red);

        let mut snapshot = resolved_snapshot();
        snapshot.comparison.regions[0].status = kdiff4_protocol::engine::RegionStatus::Diff(kdiff4_protocol::engine::HunkChange::Unchanged);
        harness.state_mut().tab.mirror = Some(Mirror::from_snapshot(snapshot.clone(), false));
        harness.step();
        assert_eq!(color(&harness, "0 / 0"), green);

        snapshot.output = None;
        snapshot.merge.clear();
        harness.state_mut().tab.mirror = Some(Mirror::from_snapshot(snapshot, false));
        harness.step();
        assert!(harness.query_by_label("1 / 1").is_none());
        assert!(harness.query_by_label("0 / 0").is_none());
    }

    #[test]
    fn without_an_output_the_status_bar_has_no_line_ending_selector() {
        use egui_kittest::kittest::Queryable;
        let mut harness = egui_kittest::Harness::builder().with_size(egui::vec2(500.0, 200.0)).build_ui(|ui| {
            egui_extras::install_image_loaders(ui.ctx());
            theme::apply_style(ui.ctx(), &config::ViewConfig::default());
            status_bar(ui, None, 0, &Language::plain_text(), None, None, None, None, None);
        });
        harness.run();
        assert!(harness.query_by_label(eol::SELECTOR_HINT).is_none());
        assert!(harness.query_by_label(eol::CONFLICT_HINT).is_none());
        assert!(harness.query_by_label("Change indentation for this merge output").is_none());
    }

    #[test]
    fn status_indentation_can_override_and_restore_the_current_file() {
        use egui_kittest::kittest::Queryable;

        let (mut app, _host, ctx) = app_with_session();
        app.apply_view(&ctx, &app.config.view.clone());
        let mut second = DocumentTab::new(&ctx, 1, kdiff4_protocol::in_process().0);
        second.mirror = Some(resolved_mirror());
        app.tab_order.push(second.id);
        app.background.push(second);

        let mut harness = egui_kittest::Harness::builder().with_size(egui::vec2(500.0, 240.0)).build_ui_state(
            |ui, app: &mut KdiffApp| {
                egui_extras::install_image_loaders(ui.ctx());
                if let Some(indentation) = app.show_status(ui).indentation {
                    app.tab.indentation_override = indentation;
                }
            },
            app,
        );
        harness.run();
        harness.get_by_value("4 tabs").click();
        harness.run();
        harness.get_by_label("Spaces").click();
        harness.run();
        harness.get_by_value("4 spaces");
        harness.get_by_value("4").set_value_accesskit(3.0);
        harness.run();
        harness.get_by_value("3 spaces");
        assert_eq!(harness.state().config.view.tab_indentation, TabIndentation::Auto);
        assert!(harness.state().background[0].indentation_override.is_none());

        harness.get_by_label("Restore defaults").click();
        harness.run();
        harness.get_by_value("4 tabs");
        assert!(harness.state().tab.indentation_override.is_none());
    }


    #[test]
    fn missing_navigation_targets_are_named() {
        assert_eq!(navigation_noun(Navigation::NextConflict), "next conflict");
        assert_eq!(navigation_noun(Navigation::PreviousDifference), "previous difference");
    }

    fn selected(app: &KdiffApp) -> Option<(Document, Position, Position)> {
        app.tab.panes.caret.map(|(document, cursor)| (document, cursor.range().0, cursor.range().1))
    }

    fn at(line: usize, column: usize) -> Position {
        Position { line, column }
    }

    /// An app searching for every character.
    fn app_finding_every_character() -> (KdiffApp, kdiff4_protocol::HostEndpoint, egui::Context) {
        let (mut app, host, ctx) = app_with_session();
        app.tab.panes.find.query = ".".to_string();
        app.tab.panes.find.options.regex = true;
        (app, host, ctx)
    }

    #[test]
    fn ctrl_f_opens_the_find_bar_with_the_keyboard() {
        let (mut app, _host, ctx) = app_with_session();
        press(&mut app, &ctx, Key::F, Modifiers::COMMAND);
        assert!(app.tab.panes.find.open && app.tab.panes.find.focus);
    }

    #[test]
    fn ctrl_f_searches_for_the_selected_text() {
        let (mut app, _host, ctx) = app_with_session();
        app.tab.panes.set_caret(Document::A, Cursor { anchor: at(1, 0), head: at(1, 1) }, None);
        press(&mut app, &ctx, Key::F, Modifiers::COMMAND);
        assert_eq!(app.tab.panes.find.query, "x");
    }

    #[test]
    fn f3_without_a_query_opens_the_find_bar() {
        let (mut app, _host, ctx) = app_with_session();
        press(&mut app, &ctx, Key::F3, Modifiers::NONE);
        assert!(app.tab.panes.find.open && app.tab.panes.find.focus);
        assert_eq!(selected(&app), None);
    }

    #[test]
    fn f3_selects_the_next_match_in_the_pane_with_the_caret() {
        let (mut app, _host, ctx) = app_finding_every_character();
        app.tab.panes.set_caret(Document::A, Cursor::at(at(0, 0)), None);
        press(&mut app, &ctx, Key::F3, Modifiers::NONE);
        assert_eq!(selected(&app), Some((Document::A, at(0, 0), at(0, 1))));
        assert_eq!(app.tab.panes.find.current, Some(0));
        press(&mut app, &ctx, Key::F3, Modifiers::NONE);
        assert_eq!(selected(&app), Some((Document::A, at(1, 0), at(1, 1))));
        press(&mut app, &ctx, Key::F3, Modifiers::NONE);
        assert_eq!(selected(&app), Some((Document::A, at(0, 0), at(0, 1))), "wraps to the first match");
        assert!(app.tab.panes.reveal_caret);
    }

    #[test]
    fn shift_f3_selects_the_previous_match_and_wraps() {
        let (mut app, _host, ctx) = app_finding_every_character();
        app.tab.panes.set_caret(Document::A, Cursor::at(at(1, 0)), None);
        press(&mut app, &ctx, Key::F3, Modifiers::SHIFT);
        assert_eq!(selected(&app), Some((Document::A, at(0, 0), at(0, 1))));
        press(&mut app, &ctx, Key::F3, Modifiers::SHIFT);
        assert_eq!(selected(&app), Some((Document::A, at(1, 0), at(1, 1))), "wraps to the last match");
    }

    #[test]
    fn ctrl_g_opens_go_to_line_with_an_empty_field() {
        let (mut app, _host, ctx) = app_with_session();
        app.tab.panes.go_to_line.text = "7".to_string();
        press(&mut app, &ctx, Key::G, Modifiers::COMMAND);
        let bar = &app.tab.panes.go_to_line;
        assert!(bar.open && bar.focus && bar.text.is_empty());
        app.tab.mirror = None;
        app.tab.panes.go_to_line.open = false;
        press(&mut app, &ctx, Key::G, Modifiers::COMMAND);
        assert!(!app.tab.panes.go_to_line.open, "nothing to go to without a session");
    }

    #[test]
    fn go_to_line_puts_the_caret_in_the_pane_that_has_it_and_closes() {
        let (mut app, _host, ctx) = app_with_session();
        app.tab.panes.set_caret(Document::D, Cursor::at(at(0, 0)), None);
        app.run_command(&ctx, UiCommand::GoToLine);
        assert_eq!(app.go_to_line_count(), lines_of(app.tab.mirror.as_ref().unwrap(), Document::D).unwrap().count());
        app.handle_go_to_line_event(&ctx, GoToLineEvent::Go(at(1, 99)));
        assert_eq!(selected(&app), Some((Document::D, at(1, 1), at(1, 1))), "the column stops at the end of the line");
        assert!(!app.tab.panes.go_to_line.open);
        assert!(app.tab.panes.reveal_caret);
    }

    #[test]
    fn go_to_line_without_a_caret_goes_in_the_first_pane_and_escape_only_closes() {
        let (mut app, _host, ctx) = app_with_session();
        app.run_command(&ctx, UiCommand::GoToLine);
        app.handle_go_to_line_event(&ctx, GoToLineEvent::Close);
        assert!(!app.tab.panes.go_to_line.open);
        assert_eq!(selected(&app), None);
        app.handle_go_to_line_event(&ctx, GoToLineEvent::Go(at(1, 0)));
        assert_eq!(selected(&app), Some((Document::A, at(1, 0), at(1, 0))));
    }

    #[test]
    fn the_search_runs_in_the_pane_that_was_clicked() {
        let (mut app, _host, ctx) = app_with_session();
        app.tab.panes.find.query = "b".to_string();
        app.tab.panes.set_caret(Document::A, Cursor::at(at(0, 0)), None);
        press(&mut app, &ctx, Key::F3, Modifiers::NONE);
        assert_eq!(selected(&app), Some((Document::A, at(0, 0), at(0, 0))), "A has no b");
        app.tab.panes.set_caret(Document::B, Cursor::at(at(1, 0)), None);
        press(&mut app, &ctx, Key::F3, Modifiers::NONE);
        assert_eq!(selected(&app), Some((Document::B, at(0, 0), at(0, 1))));
        assert_eq!(app.tab.panes.find.document, Some(Document::B));
    }

    #[test]
    fn the_output_pane_can_be_searched() {
        let (mut app, _host, ctx) = app_with_session();
        app.tab.panes.find.query = "x".to_string();
        app.tab.panes.set_caret(Document::D, Cursor::at(at(0, 0)), None);
        press(&mut app, &ctx, Key::F3, Modifiers::NONE);
        assert_eq!(selected(&app), Some((Document::D, at(1, 0), at(1, 1))));
    }

    #[test]
    fn with_all_panes_f3_goes_on_into_the_next_pane_and_around() {
        let (mut app, _host, ctx) = app_with_session();
        app.tab.panes.find.query = "x".to_string();
        app.tab.panes.find.all_panes = true;
        app.tab.panes.set_caret(Document::A, Cursor::at(at(0, 0)), None);
        let mut visited = Vec::new();
        for _ in 0..4 {
            press(&mut app, &ctx, Key::F3, Modifiers::NONE);
            visited.push(selected(&app).map(|(document, start, _)| (document, start)));
            assert_eq!(app.tab.panes.find.summary(), format!("{} of 3", (visited.len() - 1) % 3 + 1));
        }
        assert_eq!(visited, [Document::A, Document::B, Document::D, Document::A].map(|document| Some((document, at(1, 0)))));
        press(&mut app, &ctx, Key::F3, Modifiers::SHIFT);
        assert_eq!(selected(&app).map(|(document, _, _)| document), Some(Document::D));
        assert_eq!(app.tab.panes.find.document, Some(Document::D));
        assert_eq!(app.tab.panes.find.others.iter().map(|pane| pane.document).collect::<Vec<_>>(), [Document::A, Document::B]);
    }

    #[test]
    fn typing_with_all_panes_goes_to_a_pane_that_has_the_text() {
        let (mut app, _host, ctx) = app_with_session();
        app.tab.panes.set_caret(Document::A, Cursor::at(at(0, 0)), None);
        app.tab.panes.find.query = "b".to_string();
        app.tab.panes.find.open = true;
        app.handle_find_event(&ctx, FindEvent::Changed);
        assert_eq!(selected(&app), Some((Document::A, at(0, 0), at(0, 0))), "only A is searched");
        app.tab.panes.find.all_panes = true;
        app.handle_find_event(&ctx, FindEvent::Changed);
        assert_eq!(selected(&app), Some((Document::B, at(0, 0), at(0, 1))));
    }

    #[test]
    fn ctrl_h_opens_the_replace_row_and_searches_the_output() {
        let (mut app, _host, ctx) = app_with_session();
        app.tab.panes.set_caret(Document::A, Cursor::at(at(0, 0)), None);
        app.tab.panes.find.all_panes = true;
        press(&mut app, &ctx, Key::H, Modifiers::COMMAND);
        assert!(app.tab.panes.find.open && app.tab.panes.find.focus && app.tab.panes.find.replace_open);
        app.tab.panes.find.query = "x".to_string();
        app.handle_find_event(&ctx, FindEvent::Changed);
        assert_eq!(selected(&app), Some((Document::D, at(1, 0), at(1, 1))));
        assert!(app.tab.panes.find.others.is_empty());
        press(&mut app, &ctx, Key::F, Modifiers::COMMAND);
        assert!(app.tab.panes.find.open && !app.tab.panes.find.replace_open);
    }

    /// An app whose first region is an unresolved conflict without lines in D, with the caret on its marker.
    fn app_on_a_conflict_marker() -> (KdiffApp, kdiff4_protocol::HostEndpoint, egui::Context) {
        let (mut app, host, ctx) = app_with_session();
        let mut snapshot = resolved_snapshot();
        snapshot.merge[0] = kdiff4_protocol::RegionMerge { choice: kdiff4_protocol::Choice::Unresolved, edited: false, ai_resolved: false, output_lines: 0 };
        snapshot.output.as_mut().unwrap().text = "x\n".to_string();
        app.tab.mirror = Some(Mirror::from_snapshot(snapshot, false));
        app.tab.panes.set_caret(Document::D, Cursor::at(at(0, 0)), Some(0));
        (app, host, ctx)
    }

    #[test]
    fn typing_on_a_conflict_marker_replaces_the_conflict_with_the_typed_line() {
        let (mut app, host, _ctx) = app_on_a_conflict_marker();
        assert_eq!(app.tab.mirror.as_ref().unwrap().conflict_counts().map(|counts| counts.unresolved), Some(1));
        app.edit_output(EditKey::Insert("mine".to_string()));
        let mirror = app.tab.mirror.as_ref().unwrap();
        assert_eq!(mirror.output().unwrap().lines().text, "mine\nx\n");
        assert_eq!(mirror.conflict_counts().map(|counts| counts.unresolved), Some(0));
        assert_eq!(app.tab.panes.caret, Some((Document::D, Cursor::at(at(0, 4)))));
        assert_eq!(app.tab.panes.void_row, None);
        let expected = kdiff4_protocol::OutputEdit { base: kdiff4_protocol::Revision(1), range: 0..0, text: "mine\n".to_string(), region: Some(0) };
        assert_eq!(sent(app, host), [Command::EditOutput(expected)]);
    }

    #[test]
    fn enter_on_a_conflict_marker_resolves_it_as_an_empty_line_and_deleting_keys_do_nothing() {
        let (mut app, host, _ctx) = app_on_a_conflict_marker();
        for key in [EditKey::Backspace, EditKey::Delete, EditKey::DeleteWordLeft, EditKey::DeleteWordRight] {
            app.edit_output(key);
        }
        assert_eq!(app.tab.mirror.as_ref().unwrap().output().unwrap().lines().text, "x\n");
        assert_eq!(app.tab.mirror.as_ref().unwrap().conflict_counts().map(|counts| counts.unresolved), Some(1));
        app.edit_output(EditKey::Newline);
        assert_eq!(app.tab.mirror.as_ref().unwrap().output().unwrap().lines().text, "\nx\n");
        assert_eq!(app.tab.mirror.as_ref().unwrap().conflict_counts().map(|counts| counts.unresolved), Some(0));
        assert_eq!(sent(app, host).len(), 1);
    }

    #[test]
    fn replace_needs_an_output() {
        let (mut app, _host, ctx) = app_with_session();
        let mut snapshot = resolved_snapshot();
        snapshot.output = None;
        snapshot.merge.clear();
        app.tab.mirror = Some(Mirror::from_snapshot(snapshot, false));
        assert!(!app.command_state(UiCommand::Replace).enabled);
        press(&mut app, &ctx, Key::H, Modifiers::COMMAND);
        app.run_command(&ctx, UiCommand::Replace);
        assert!(!app.tab.panes.find.open && !app.tab.panes.find.replace_open);
    }

    #[test]
    fn replace_edits_the_selected_match_and_goes_to_the_next() {
        let (mut app, host, ctx) = app_with_session();
        app.run_command(&ctx, UiCommand::Replace);
        app.tab.panes.find.query = "(b|x)".to_string();
        app.tab.panes.find.options.regex = true;
        app.tab.panes.find.replacement = "<$1>".to_string();
        app.handle_find_event(&ctx, FindEvent::Replace);
        assert_eq!(selected(&app), Some((Document::D, at(0, 0), at(0, 1))), "the first Replace only selects");
        assert_eq!(app.tab.mirror.as_ref().unwrap().output().unwrap().lines().text, "b\nx\n");
        app.handle_find_event(&ctx, FindEvent::Replace);
        assert_eq!(app.tab.mirror.as_ref().unwrap().output().unwrap().lines().text, "<b>\nx\n");
        assert_eq!(selected(&app), Some((Document::D, at(1, 0), at(1, 1))));
        app.tab.panes.find.replacement.clear();
        app.handle_find_event(&ctx, FindEvent::Replace);
        assert_eq!(app.tab.mirror.as_ref().unwrap().output().unwrap().lines().text, "<b>\n\n");
        let edits: Vec<(std::ops::Range<usize>, String)> = sent(app, host)
            .into_iter()
            .map(|command| match command {
                Command::EditOutput(edit) => (edit.range, edit.text),
                other => panic!("expected an edit, got {other:?}"),
            })
            .collect();
        assert_eq!(edits, [(0..1, "<b>".to_string()), (4..5, String::new())]);
    }

    #[test]
    fn replace_all_sends_every_replacement_in_one_command() {
        let (mut app, host, ctx) = app_with_session();
        app.run_command(&ctx, UiCommand::Replace);
        app.tab.panes.find.query = "q".to_string();
        app.handle_find_event(&ctx, FindEvent::ReplaceAll);
        assert_eq!(app.tab.status.as_ref().map(|status| status.text.as_str()), Some("Nothing to replace"));
        app.tab.panes.find.query = ".".to_string();
        app.tab.panes.find.options.regex = true;
        app.tab.panes.find.replacement = "$0$0".to_string();
        app.handle_find_event(&ctx, FindEvent::ReplaceAll);
        assert!(app.tab.may_discard_work());
        let id = app.tab.pending.keys().next().cloned().unwrap();
        app.handle_message(&ctx, HostMessage::Response(Response { id, result: Ok(()) }));
        assert_eq!(app.tab.status.as_ref().map(|status| status.text.as_str()), Some("Replaced 2 matches"));
        let replacements = vec![
            kdiff4_protocol::OutputReplacement { range: 0..1, text: "bb".to_string() },
            kdiff4_protocol::OutputReplacement { range: 2..3, text: "xx".to_string() },
        ];
        assert_eq!(sent(app, host), [Command::ReplaceInOutput { base: kdiff4_protocol::Revision(1), replacements }]);
    }

    #[test]
    fn typing_in_the_find_bar_selects_the_first_match_from_the_caret() {
        let (mut app, _host, ctx) = app_with_session();
        app.tab.panes.set_caret(Document::A, Cursor::at(at(0, 1)), None);
        app.tab.panes.find.query = "x".to_string();
        app.tab.panes.find.open = true;
        app.handle_find_event(&ctx, FindEvent::Changed);
        assert_eq!(selected(&app), Some((Document::A, at(1, 0), at(1, 1))));
    }

    #[test]
    fn closing_the_find_bar_keeps_the_query_and_the_selection() {
        let (mut app, _host, ctx) = app_finding_every_character();
        press(&mut app, &ctx, Key::F3, Modifiers::NONE);
        app.handle_find_event(&ctx, FindEvent::Close);
        assert!(!app.tab.panes.find.open && app.tab.panes.find.matches.is_empty());
        assert_eq!(app.tab.panes.find.query, ".");
        assert!(selected(&app).is_some());
    }

    #[test]
    fn f3_after_closing_the_find_bar_continues_the_search() {
        let (mut app, _host, ctx) = app_finding_every_character();
        app.tab.panes.set_caret(Document::A, Cursor::at(at(0, 0)), None);
        press(&mut app, &ctx, Key::F3, Modifiers::NONE);
        app.handle_find_event(&ctx, FindEvent::Close);
        press(&mut app, &ctx, Key::F3, Modifiers::NONE);
        assert_eq!(selected(&app), Some((Document::A, at(1, 0), at(1, 1))));
        assert!(app.tab.panes.find.open);
    }

    use crate::update_check::{ReleaseInfo, UpdateError};
    use crate::update_dialog::AvailableAction;
    use semver::Version;

    fn update_release(url: &str) -> ReleaseInfo {
        ReleaseInfo {
            version: Version::new(9, 0, 0),
            tag: "v9.0.0".to_string(),
            notes: "notes".to_string(),
            page_url: "https://example.com/release".to_string(),
            assets: vec![crate::update_check::ReleaseAsset {
                name: crate::update_check::platform_asset_name(),
                size: 10,
                url: url.to_string(),
            }],
        }
    }

    fn app_without_config_file() -> (KdiffApp, egui::Context) {
        let (mut app, _host, ctx) = app_with_session();
        app.config_path = None;
        (app, ctx)
    }

    #[test]
    fn skipping_a_version_remembers_it() {
        let (mut app, ctx) = app_without_config_file();
        app.updater.update_window = Some(UpdateWindow::Available(update_release("https://example.com/kdiff4")));
        let Some(UpdateWindow::Available(release)) = app.updater.update_window.take() else {
            panic!("the window should offer the release");
        };
        app.updater.handle_update_choice(&ctx, &mut app.config.updates, AvailableAction::SkipVersion, release);
        assert_eq!(app.config.updates.skipped_version.as_deref(), Some("9.0.0"));
        assert!(app.updater.update_window.is_none());
    }

    #[test]
    fn remind_me_later_remembers_nothing() {
        let (mut app, ctx) = app_without_config_file();
        app.updater.handle_update_choice(&ctx, &mut app.config.updates, AvailableAction::RemindLater, update_release("https://example.com/kdiff4"));
        assert_eq!(app.config.updates.skipped_version, None);
        assert!(app.updater.update_window.is_none());
    }

    #[test]
    fn installing_over_an_insecure_address_is_refused() {
        let (mut app, ctx) = app_without_config_file();
        app.updater.start_install(&ctx, update_release("http://example.com/kdiff4"));
        match app.updater.update_window {
            Some(UpdateWindow::Message { ref text, .. }) => assert!(text.contains("insecure"), "{text}"),
            _ => panic!("the refusal should be shown"),
        }
    }

    #[test]
    fn failed_install_is_reported_in_a_window() {
        let (mut app, _ctx) = app_without_config_file();
        app.updater.finish_install(PathBuf::from("kdiff4.exe"), Err(UpdateError::Download("connection reset".to_string())));
        match app.updater.update_window {
            Some(UpdateWindow::Message { ref title, ref text }) => {
                assert_eq!(title, "Update Failed");
                assert!(text.contains("connection reset"));
            }
            _ => panic!("the failure should be shown"),
        }
    }

    #[test]
    fn canceled_install_closes_quietly() {
        let (mut app, _ctx) = app_without_config_file();
        app.updater.finish_install(PathBuf::from("kdiff4.exe"), Err(UpdateError::Canceled));
        assert!(app.updater.update_window.is_none());
    }

    #[test]
    fn an_installed_start_menu_shortcut_is_reported_with_its_path() {
        let (mut app, _ctx) = app_without_config_file();
        app.finish_shortcut_install(Ok(PathBuf::from("C:\\Start Menu\\Programs\\Kdiff4.lnk")));
        match app.updater.update_window {
            Some(UpdateWindow::Message { ref title, ref text }) => {
                assert_eq!(title, "Start Menu Shortcut");
                assert!(text.contains("C:\\Start Menu\\Programs\\Kdiff4.lnk"), "{text}");
            }
            _ => panic!("the result should be shown"),
        }
    }

    #[test]
    fn a_failed_start_menu_shortcut_is_reported_with_the_reason() {
        let (mut app, _ctx) = app_without_config_file();
        app.finish_shortcut_install(Err(ShortcutError::Script("access denied".to_string())));
        match app.updater.update_window {
            Some(UpdateWindow::Message { ref text, .. }) => assert!(text.contains("Cannot add Kdiff4 to the Start menu") && text.contains("access denied"), "{text}"),
            _ => panic!("the failure should be shown"),
        }
    }

    #[test]
    fn an_open_update_window_blocks_pane_keys() {
        let (mut app, ctx) = app_without_config_file();
        app.updater.update_window = Some(UpdateWindow::Message {
            title: "t".to_string(),
            text: "x".to_string(),
        });
        app.tab.panes.caret = Some((Document::D, Default::default()));
        let before = app.tab.status.clone();
        ctx.input_mut(|input| input.events.push(egui::Event::Text("typed".to_string())));
        app.handle_pane_keys(&ctx);
        assert_eq!(app.tab.status, before);
        assert!(app.tab.mirror.as_ref().and_then(|mirror| mirror.output()).is_none_or(|output| !output.modified));
    }


    #[test]
    fn help_opens_about_and_escape_dismisses_it() {
        use egui_kittest::kittest::Queryable;

        let (app, _ctx) = app_without_config_file();
        let mut harness = egui_kittest::Harness::builder().with_size(egui::vec2(700.0, 700.0)).build_ui_state(
            |ui, app: &mut KdiffApp| {
                app.show_menu(ui);
                app.show_update_window(ui.ctx());
            },
            app,
        );
        harness.run_steps(3);
        harness.get_by_label("Help").click();
        harness.run_steps(2);
        harness.get_by_label("About Kdiff4...").click();
        harness.run_steps(3);
        assert!(matches!(harness.state().updater.update_window, Some(UpdateWindow::About)));
        harness.get_by_label(env!("KDIFF4_BUILD_COMMIT"));
        harness.get_by_label(about_dialog::REPOSITORY_URL);
        assert!(harness.query_by_label("Close").is_none());
        harness.key_press(Key::Escape);
        harness.run_steps(2);
        assert!(harness.state().updater.update_window.is_none());
    }


    #[test]
    fn escape_closes_about_without_sending_engine_commands() {
        let (mut app, host, ctx) = app_with_session();
        app.updater.update_window = Some(UpdateWindow::About);
        ctx.run_pass(egui::RawInput::default(), |ctx| app.show_update_window(ctx)).drop_without_applying_deltas();
        let events = vec![egui::Event::Key {
            key: Key::Escape,
            physical_key: Some(Key::Escape),
            pressed: true,
            repeat: false,
            modifiers: Modifiers::NONE,
        }];
        ctx.run_pass(egui::RawInput { events, ..Default::default() }, |ctx| app.show_update_window(ctx)).drop_without_applying_deltas();
        assert!(app.updater.update_window.is_none());
        assert_eq!(sent(app, host), []);
    }


    #[test]
    fn native_about_link_opens_from_mouse_and_keyboard_and_native_close_dismisses_it() {
        use std::sync::{Arc, Mutex};

        let (mut app, ctx) = app_without_config_file();
        app.updater.update_window = Some(UpdateWindow::About);
        ctx.set_embed_viewports(false);
        ctx.enable_accesskit();
        let pending = Arc::new(Mutex::new((Vec::<egui::Event>::new(), Vec::<egui::ViewportEvent>::new())));
        let outputs = Arc::new(Mutex::new(Vec::<egui::PlatformOutput>::new()));
        let renderer_pending = pending.clone();
        let renderer_outputs = outputs.clone();
        egui::Context::set_immediate_viewport_renderer(move |ctx, mut viewport| {
            assert_eq!(viewport.ids.this, egui::ViewportId::from_hash_of("about_dialog"));
            assert_eq!(viewport.builder.close_button, Some(true));
            let (events, viewport_events) = std::mem::take(&mut *renderer_pending.lock().unwrap());
            let mut input = egui::RawInput {
                viewport_id: viewport.ids.this,
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, viewport.builder.inner_size.expect("About test: missing native size"))),
                events,
                ..Default::default()
            };
            let info = input.viewports.entry(viewport.ids.this).or_default();
            info.focused = Some(true);
            info.events = viewport_events;
            let output = ctx.run_ui(input, |ui| (viewport.viewport_ui_cb)(ui));
            renderer_outputs.lock().unwrap().push(output.platform_output.clone());
            output.drop_without_applying_deltas();
        });
        let mut frame = || {
            ctx.run_pass(egui::RawInput::default(), |ctx| {
                app.show_update_window(ctx);
                app.dialogs.end_frame(None);
            }).drop_without_applying_deltas();
            matches!(app.updater.update_window, Some(UpdateWindow::About))
        };
        for _ in 0..4 {
            assert!(frame());
        }
        let opened_urls = || outputs.lock().unwrap()
            .iter()
            .flat_map(|output| {
                output.commands
                    .iter()
                    .filter_map(|command| match command {
                        egui::OutputCommand::OpenUrl(url) => Some(url.url.clone()),
                        _ => None,
                    })
            })
            .collect::<Vec<_>>();
        assert!(opened_urls().is_empty());
        for key in [Key::Tab, Key::Enter] {
            for pressed in [true, false] {
                pending.lock().unwrap().0.push(egui::Event::Key { key, physical_key: Some(key), pressed, repeat: false, modifiers: Modifiers::NONE });
                assert!(frame());
            }
            assert!(frame());
        }
        assert_eq!(opened_urls(), [about_dialog::REPOSITORY_URL]);
        let bounds = outputs.lock().unwrap().iter().rev().find_map(|output| {
            output.accesskit_update.as_ref()?.nodes.iter().find_map(|(_, node)| {
                (node.label().as_deref() == Some(about_dialog::REPOSITORY_URL)).then(|| node.bounds()).flatten()
            })
        }).expect("About test: missing repository link in native window");
        let pos = egui::pos2((bounds.x0 + bounds.x1) as f32 / 2.0, (bounds.y0 + bounds.y1) as f32 / 2.0);
        pending.lock().unwrap().0.push(egui::Event::PointerMoved(pos));
        assert!(frame());
        assert_eq!(outputs.lock().unwrap().last().unwrap().cursor_icon, egui::CursorIcon::PointingHand);
        for pressed in [true, false] {
            pending.lock().unwrap().0.push(egui::Event::PointerButton { pos, button: egui::PointerButton::Primary, pressed, modifiers: Modifiers::NONE });
            assert!(frame());
            if pressed {
                assert_eq!(opened_urls(), [about_dialog::REPOSITORY_URL]);
            }
        }
        assert_eq!(opened_urls(), [about_dialog::REPOSITORY_URL, about_dialog::REPOSITORY_URL]);
        pending.lock().unwrap().1.push(egui::ViewportEvent::Close);
        assert!(!frame());
        assert_eq!(opened_urls().len(), 2);
    }


    fn two_way_diff_snapshot(changed_lines: &[usize]) -> kdiff4_protocol::Snapshot {
        use kdiff4_protocol::engine::{Comparison, ComparisonOptions, EngineCapabilities, HunkChange, Region, RegionStatus, Row};
        use kdiff4_protocol::{DocumentText, EolStyle, Revision, Snapshot};

        let line_count = changed_lines.iter().copied().max().map_or(2, |max| max + 2);
        let text: String = (0..line_count).map(|index| format!("{index}\n")).collect();
        let lines: Vec<std::ops::Range<usize>> = (0..line_count).map(|index| index * 2..index * 2 + 1).collect();
        let source = |document: Document| DocumentText {
            document: document.clone(),
            path: PathBuf::from(format!("{}.txt", document.letter())),
            label: None,
            eol: Some(EolStyle::Lf),
            text: text.clone(),
            lines: lines.clone(),
            allow_missing: false,
        };
        let regions: Vec<Region> = (0..line_count)
            .map(|index| Region {
                hunks: vec![index..index + 1, index..index + 1],
                status: if changed_lines.contains(&index) { RegionStatus::Diff(HunkChange::Modified) } else { RegionStatus::Diff(HunkChange::Unchanged) },
                rows: vec![Row { lines: vec![Some(index), Some(index)] }],
            })
            .collect();
        Snapshot {
            revision: Revision(1),
            documents: vec![source(Document::A), source(Document::B)],
            output: None,
            comparison: Comparison { regions },
            engine: EngineCapabilities::default(),
            merge: Vec::new(),
            options: ComparisonOptions::default(),
            current_region: changed_lines.first().copied(),
            char_diffs: Vec::new(),
            alignments: kdiff4_protocol::Alignments::default(),
        }
    }


    /// Responds to every pending request on the active tab's host the way the real host does, advancing `app` through events.
    fn drive_navigation_hosts(app: &mut KdiffApp, ctx: &egui::Context, hosts: &[kdiff4_protocol::HostEndpoint]) {
        let tab_id = app.tab.id;
        let pending_count = app.tab.pending.len();
        for _ in 0..pending_count {
            let Some(request) = hosts[tab_id].recv() else { break };
            let region = match request.command {
                Command::Navigate { from, to, .. } => {
                    app.tab.mirror.as_ref().and_then(|mirror| mirror.conflict_from(from, to == Navigation::NextConflict))
                }
                Command::SetCurrentRegion { region, .. } => region,
                _ => None,
            };
            if let Some(region) = region {
                let revision = app.tab.mirror.as_ref().map_or(kdiff4_protocol::Revision(1), Mirror::revision);
                hosts[tab_id].send(HostMessage::Event(Event::CurrentRegion(kdiff4_protocol::CurrentRegion {
                    revision,
                    region: Some(region),
                    cause: Some(request.id.clone()),
                }))).unwrap();
            }
            hosts[tab_id].send(HostMessage::Response(Response { id: request.id, result: Ok(()) })).unwrap();
        }
        app.drain_messages(ctx, true);
    }


    #[test]
    fn f7_and_shift_f7_navigate_conflicts_across_tabs_with_wrap_confirmation_ignoring_no_cycling() {
        let (mut app, _launch, hosts, ctx) = app_taking_launches();
        // Default no-cycling setting is ON and must not affect F7 / Shift+F7.
        assert!(app.view().stop_at_tab_ends);

        // Tab 0 has conflicts at regions 1 and 3; Tab 1 has none; Tab 2 has one conflict at region 2.
        app.tab.mirror = Some(Mirror::from_snapshot(two_way_diff_snapshot(&[1, 3]), false));
        app.jump_to(1);
        assert!(app.activate_new_tab(&ctx));
        app.tab.mirror = Some(Mirror::from_snapshot(two_way_diff_snapshot(&[]), false));
        assert!(app.activate_new_tab(&ctx));
        app.tab.mirror = Some(Mirror::from_snapshot(two_way_diff_snapshot(&[2]), false));
        app.jump_to(2);
        app.activate_tab(&ctx, 0);
        assert_eq!((app.tab.id, app.tab.mirror.as_ref().unwrap().current_region()), (0, Some(1)));

        // F7 within Tab 0: region 1 -> region 3.
        press(&mut app, &ctx, Key::F7, Modifiers::NONE);
        drive_navigation_hosts(&mut app, &ctx, &hosts.borrow());
        assert_eq!((app.tab.id, app.tab.mirror.as_ref().unwrap().current_region()), (0, Some(3)));
        assert!(app.conflict_popup.is_none());

        // F7 from last conflict of Tab 0 skips Tab 1 (no conflicts) and jumps to Tab 2 region 2.
        press(&mut app, &ctx, Key::F7, Modifiers::NONE);
        drive_navigation_hosts(&mut app, &ctx, &hosts.borrow());
        assert_eq!((app.tab.id, app.tab.mirror.as_ref().unwrap().current_region()), (2, Some(2)));
        assert!(app.conflict_popup.is_none());

        // F7 on the very last conflict of the very last file shows the popup and arms wrap-around.
        press(&mut app, &ctx, Key::F7, Modifiers::NONE);
        assert_eq!(app.tab.id, 2);
        assert_eq!(app.conflict_wrap_armed, Some(true));
        assert_eq!(app.conflict_popup.as_ref().map(|popup| popup.text.as_str()), Some(conflict_popup::NO_MORE_CONFLICTS_TEXT));

        // Pressing F7 again hides the popup immediately and wraps to Tab 0 region 1.
        press(&mut app, &ctx, Key::F7, Modifiers::NONE);
        assert!(app.conflict_popup.is_none(), "pressing F7 again hides the popup immediately");
        assert_eq!(app.conflict_wrap_armed, None);
        drive_navigation_hosts(&mut app, &ctx, &hosts.borrow());
        assert_eq!((app.tab.id, app.tab.mirror.as_ref().unwrap().current_region()), (0, Some(1)));

        // Shift+F7 on the very first conflict of the very first file shows the backward popup and arms backward wrap.
        press(&mut app, &ctx, Key::F7, Modifiers::SHIFT);
        assert_eq!(app.tab.id, 0);
        assert_eq!(app.conflict_wrap_armed, Some(false));
        assert_eq!(app.conflict_popup.as_ref().map(|popup| popup.text.as_str()), Some(conflict_popup::NO_PREVIOUS_CONFLICTS_TEXT));

        // Pressing Shift+F7 again hides the popup immediately and wraps to Tab 2 region 2.
        press(&mut app, &ctx, Key::F7, Modifiers::SHIFT);
        assert!(app.conflict_popup.is_none());
        drive_navigation_hosts(&mut app, &ctx, &hosts.borrow());
        assert_eq!((app.tab.id, app.tab.mirror.as_ref().unwrap().current_region()), (2, Some(2)));

        // Shift+F7 from Tab 2 skips Tab 1 and jumps back to Tab 0's last conflict (region 3).
        press(&mut app, &ctx, Key::F7, Modifiers::SHIFT);
        drive_navigation_hosts(&mut app, &ctx, &hosts.borrow());
        assert_eq!((app.tab.id, app.tab.mirror.as_ref().unwrap().current_region()), (0, Some(3)));
    }


    #[test]
    fn f7_popup_appears_near_caret_hides_after_two_seconds_and_hides_immediately_on_repeat_press() {
        let (mut app, _launch, hosts, _ctx) = app_taking_launches();
        app.tab.mirror = Some(Mirror::from_snapshot(two_way_diff_snapshot(&[1]), false));
        app.jump_to(1);
        let mut frame = eframe::Frame::_new_kittest();
        let mut harness = egui_kittest::Harness::builder()
            .with_size(egui::vec2(960.0, 640.0))
            .with_accessibility_check(false)
            .with_context_setup(egui_extras::install_image_loaders)
            .build_ui_state(
                |ui, app: &mut KdiffApp| {
                    drive_navigation_hosts(app, ui.ctx(), &hosts.borrow());
                    eframe::App::ui(app, ui, &mut frame);
                },
                app,
            );
        harness.input_mut().time = Some(1.0);
        harness.step();
        assert!(harness.state().tab.panes.caret_rect.is_some(), "layout records the caret rect for popup anchoring");

        let popup_visible = |harness: &egui_kittest::Harness<'_, KdiffApp>| {
            harness.output().shapes.iter().any(|shape| {
                matches!(&shape.shape, egui::epaint::Shape::Text(text) if text.galley.job.text == conflict_popup::NO_MORE_CONFLICTS_TEXT)
            })
        };

        // Press F7 at t=1.0 on the only conflict -> popup appears near the caret.
        harness.input_mut().events.push(egui::Event::Key { key: Key::F7, physical_key: Some(Key::F7), pressed: true, repeat: false, modifiers: Modifiers::NONE });
        harness.input_mut().time = Some(1.0);
        harness.step();
        assert!(popup_visible(&harness));
        assert!(harness.state().conflict_popup.as_ref().and_then(|popup| popup.anchor).is_some());

        // Still visible at t=2.5 (1.5s elapsed), then gone at t=3.0 (2.0s elapsed).
        harness.input_mut().time = Some(2.5);
        harness.step();
        assert!(popup_visible(&harness));

        harness.input_mut().time = Some(3.0);
        harness.step();
        assert!(!popup_visible(&harness));
        assert!(harness.state().conflict_popup.is_none());

        // Trigger the popup again, then press F7 immediately while visible -> hides on the very same frame.
        harness.state_mut().dismiss_conflict_wrap();
        harness.input_mut().events.push(egui::Event::Key { key: Key::F7, physical_key: Some(Key::F7), pressed: true, repeat: false, modifiers: Modifiers::NONE });
        harness.input_mut().time = Some(4.0);
        harness.step();
        assert!(popup_visible(&harness));

        harness.input_mut().events.push(egui::Event::Key { key: Key::F7, physical_key: Some(Key::F7), pressed: true, repeat: false, modifiers: Modifiers::NONE });
        harness.input_mut().time = Some(4.2);
        harness.step();
        assert!(!popup_visible(&harness), "second F7 press hides the popup immediately");
        assert!(harness.state().conflict_popup.is_none());
    }


    #[test]
    fn f7_reports_no_conflicts_when_none_exist_and_clears_on_caret_move() {
        let (mut app, _launch, _hosts, ctx) = app_taking_launches();
        app.tab.mirror = Some(Mirror::from_snapshot(two_way_diff_snapshot(&[]), false));
        press(&mut app, &ctx, Key::F7, Modifiers::NONE);
        assert_eq!(app.conflict_wrap_armed, None);
        assert_eq!(app.conflict_popup.as_ref().map(|popup| popup.text.as_str()), Some(conflict_popup::NO_CONFLICTS_TEXT));

        app.move_caret(Motion::Down, false);
        assert!(app.conflict_popup.is_none());
    }


    #[test]
    fn a_wheel_notch_over_a_pane_leaves_egui_nothing_to_spread() {
        use eframe::App;

        let (mut app, _host, ctx) = app_with_session();
        // egui finds the layer under the pointer once a frame has laid it out.
        let screen_rect = Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(600.0, 300.0)));
        ctx.run_ui(egui::RawInput { screen_rect, ..Default::default() }, |_| {}).drop_without_applying_deltas();
        app.tab.panes.pane_hit_rects[0] = Some((egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(300.0, 300.0)), egui::LayerId::background()));
        let over_pane = egui::pos2(100.0, 100.0);
        let elsewhere = egui::pos2(500.0, 100.0);
        let line = egui::MouseWheelUnit::Line;
        let down = egui::vec2(0.0, -1.0);
        let default = egui::InputOptions::default().line_scroll_speed;
        let mut speed_for = |pointer: egui::Pos2, unit: egui::MouseWheelUnit, delta: egui::Vec2, modifiers: Modifiers| {
            let wheel = egui::Event::MouseWheel { unit, delta, modifiers, phase: egui::TouchPhase::Move, source: egui::MouseWheelSource::Wheel };
            let mut input = egui::RawInput { events: vec![egui::Event::PointerMoved(pointer), wheel.clone()], ..Default::default() };
            app.raw_input_hook(&ctx, &mut input);
            assert_eq!(input.events, [egui::Event::PointerMoved(pointer), wheel], "the panes still get the notch");
            ctx.options(|options| options.input_options.line_scroll_speed)
        };
        assert_eq!(speed_for(over_pane, line, down, Modifiers::NONE), 0.0);
        assert_eq!(speed_for(elsewhere, line, down, Modifiers::NONE), default, "a list or dialog scrolls with egui");
        assert_eq!(speed_for(over_pane, line, down, Modifiers::COMMAND), default, "zoom");
        assert_eq!(speed_for(over_pane, line, down, Modifiers::SHIFT), default, "sideways with Shift");
        assert_eq!(speed_for(over_pane, line, egui::vec2(-1.0, 0.0), Modifiers::NONE), default, "sideways with a tilted wheel");
        assert_eq!(speed_for(over_pane, egui::MouseWheelUnit::Point, down, Modifiers::NONE), default, "a trackpad");

        app.raw_input_hook(&ctx, &mut egui::RawInput::default());
        assert_eq!(ctx.options(|options| options.input_options.line_scroll_speed), default, "a frame without the wheel");
    }


    #[test]
    fn status_bar_shows_job_progress_and_cancel_button_sends_cancel() {
        use egui_kittest::kittest::Queryable;

        let (mut app, host, ctx) = app_with_session();
        let reload = app.send(Command::Reload { confirmed: true }, Pending::Reload).unwrap();
        let _ = host.recv().unwrap();
        app.handle_message(
            &ctx,
            HostMessage::Event(Event::Progress(JobProgress {
                cause: Some(reload.clone()),
                job: JobKind::Reload,
                done: 1,
                total: 4,
            })),
        );
        let mut harness = egui_kittest::Harness::builder().with_size(egui::vec2(600.0, 200.0)).build_ui_state(
            |ui, app: &mut KdiffApp| {
                egui_extras::install_image_loaders(ui.ctx());
                theme::apply_style(ui.ctx(), &config::ViewConfig::default());
                let picks = app.show_status(ui);
                if picks.cancel_job {
                    app.cancel_active_job();
                }
            },
            app,
        );
        harness.run();
        assert!(harness.query_by_label("Reloading…").is_some());
        harness.get_by_label("Cancel").click();
        harness.run();
        assert!(harness.state().tab.canceling_job);
        assert_eq!(host.try_recv().unwrap().unwrap().command, Command::Cancel);

        let app = harness.state_mut();
        app.handle_message(
            &ctx,
            HostMessage::Response(Response {
                id: reload,
                result: Err(kdiff4_protocol::ProtocolError {
                    kind: ErrorKind::Canceled,
                    message: "comparison canceled".to_string(),
                }),
            }),
        );
        assert!(app.tab.active_job.is_none());
        assert!(!app.tab.canceling_job);
        assert_eq!(app.tab.status.as_ref().map(|status| (status.text.as_str(), status.is_error)), Some(("Canceled", false)));
    }
}
