mod about_dialog;
mod alignment_gutter;
mod animation;
mod app;
mod autoscroll;
mod bottom_controls;
mod char_diff;
mod command_palette;
mod config;
mod conflict_popup;
mod dialog_window;
mod document_tabs;
mod editing;
mod eol;
mod find;
mod folding;
mod go_to_line;
mod fonts;
mod heuristics_dialog;
mod icons;
mod inset_dialog;
mod language;
mod messages;
mod minimap;
mod mirror;
mod open_dialog;
mod overview;
mod panes;
mod paths;
mod rows;
mod scroll;
mod self_update;
mod settings_dialog;
mod shortcuts_dialog;
mod source_header;
mod start_menu;
mod sticky;
mod text_view;
mod theme;
mod ui_commands;
mod update_check;
mod update_dialog;
mod updater;
mod window_frame;
mod window_placement;

use std::any::Any;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender};

use kdiff4_protocol::{Client, Document, Labels, OpenFiles};
use thiserror::Error;

pub use config::has_tabs_to_restore;
pub use paths::{clean_path, clean_path_text};
pub use source_header::order_open_files;

#[derive(Debug, Error)]
pub enum GuiError {
    #[error("cannot start the window: {0}")]
    Eframe(String),
}


/// Files to open in one or more tabs, paths to prefill when the invocation supplied fewer than two inputs, the tabs to restore on launch, or a request to show the Open dialog.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OpenDocument {
    Open(OpenFiles),
    OpenMany(Vec<OpenFiles>),
    Prefill(Vec<(Document, PathBuf)>, Labels),
    Restore { force: bool },
    OpenDialog,
}


/// One tab's document handed off across an in-place update restart.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HandoffDocument {
    Open(OpenFiles),
    Prefill(Vec<(Document, PathBuf)>, Labels),
}


/// One open tab handed off from the closing window to the updated executable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HandoffTab {
    pub document: HandoffDocument,
    pub required_output: Option<PathBuf>,
    /// Instance request directory name when a CLI launcher is waiting for this tab.
    pub request_id: Option<String>,
}


/// What the GUI returns when exiting for an in-place update restart so the updated executable takes over its tabs and waiting CLI launchers.
pub struct RestartRequest {
    pub exe: PathBuf,
    pub tabs: Vec<HandoffTab>,
    pub active: usize,
    /// Request IDs whose batch already recorded a failed sibling tab before the restart.
    pub failed_requests: Vec<String>,
    /// Keeps handed-off completion channels and unread launch requests alive until the launch server hands them off.
    _keep_alive: Vec<Box<dyn Any + Send>>,
}


impl RestartRequest {
    pub(crate) fn new(
        exe: PathBuf,
        tabs: Vec<HandoffTab>,
        active: usize,
        failed_requests: Vec<String>,
        keep_alive: Vec<Box<dyn Any + Send>>,
    ) -> Self {
        Self { exe, tabs, active, failed_requests, _keep_alive: keep_alive }
    }
}


/// One tab restored in the restarted window after an update, with an optional index into `HandoffState::completions`.
pub struct RestoredTab {
    pub document: HandoffDocument,
    pub required_output: Option<PathBuf>,
    pub completion_group: Option<usize>,
}


/// A waiting CLI launcher re-attached to one or more restored tabs after an update restart.
pub struct RestoredCompletion {
    pub request_id: String,
    pub result: Sender<bool>,
    pub canceled: Arc<AtomicBool>,
    pub initial_ok: bool,
}


/// Tabs and waiting CLI launchers handed off from the previous window across an update restart.
pub struct HandoffState {
    pub tabs: Vec<RestoredTab>,
    pub active: usize,
    pub completions: Vec<RestoredCompletion>,
}


pub struct OpenRequest {
    pub document: OpenDocument,
    pub completion: OpenCompletion,
}


pub enum OpenCompletion {
    TabClosed { request_id: String, result: Sender<bool>, canceled: Arc<AtomicBool> },
    Dispatched { result: Sender<bool> },
}


impl OpenCompletion {
    pub fn is_canceled(&self) -> bool {
        match self {
            Self::TabClosed { canceled, .. } => canceled.load(Ordering::Acquire),
            Self::Dispatched { .. } => false,
        }
    }
}


pub enum LaunchEvent {
    Request(OpenRequest),
    Handoff(HandoffState),
}


/// Picks the first `OpenFiles` that tab 0 will open on startup so it can be sent before the window is created.
fn first_startup_open(events: &[LaunchEvent], config: &config::GuiConfig) -> Option<OpenFiles> {
    for event in events {
        match event {
            LaunchEvent::Handoff(state) => {
                return match state.tabs.first().map(|tab| &tab.document) {
                    Some(HandoffDocument::Open(files)) => Some(files.clone()),
                    Some(HandoffDocument::Prefill(..)) | None => None,
                };
            }
            LaunchEvent::Request(request) => {
                if request.completion.is_canceled() {
                    continue;
                }
                match &request.document {
                    OpenDocument::Open(files) => return Some(files.clone()),
                    OpenDocument::OpenMany(list) => {
                        if list.is_empty() {
                            continue;
                        }
                        let mut ordered = list.clone();
                        source_header::order_open_files(&mut ordered);
                        return ordered.into_iter().next();
                    }
                    OpenDocument::Restore { force } => {
                        if (*force || config.view.restore_tabs) && !config.tabs.open.is_empty() {
                            return config.tabs.open.first().cloned();
                        }
                    }
                    OpenDocument::Prefill(..) => return None,
                    OpenDocument::OpenDialog => {}
                }
            }
        }
    }
    None
}


/// Runs the window on the calling thread until the user closes it.
pub fn run(
    mut client: Client,
    new_client: impl Fn() -> std::io::Result<Client> + 'static,
    incoming: Receiver<LaunchEvent>,
    set_waker: impl FnOnce(Box<dyn Fn() + Send + Sync>),
) -> Result<Option<RestartRequest>, GuiError> {
    let startup_config = app::load_startup_config();
    let startup_events: Vec<LaunchEvent> = incoming.try_iter().collect();
    let plan = window_placement::startup_window_plan(startup_config.config.window.as_ref(), &startup_events, &startup_config.config);
    let preopened = first_startup_open(&startup_events, &startup_config.config).and_then(|files| {
        let started_at = std::time::Instant::now();
        client
            .send(kdiff4_protocol::Command::Open(files.clone()))
            .ok()
            .map(|id| app::PreopenedRequest { id, files, started_at })
    });
    let viewport = egui::ViewportBuilder::default()
        .with_title(app::WINDOW_TITLE)
        .with_inner_size(plan.inner_size)
        .with_maximized(plan.maximized)
        .with_icon(icons::application());
    let options = native_options(viewport);
    let (restart, restarted) = std::sync::mpsc::channel();
    eframe::run_native(app::WINDOW_TITLE, options, Box::new(move |cc| {
            let ctx = cc.egui_ctx.clone();
            set_waker(Box::new(move || ctx.request_repaint()));
            let mut app = app::KdiffApp::new_with_config(&cc.egui_ctx, client, new_client, startup_config);
            app.restore_window(cc, plan);
            if let Some(preopened) = preopened {
                app.install_preopened(preopened);
            }
            app.connect_launches(incoming, restart);
            app.receive_startup_events(&cc.egui_ctx, startup_events);
            app.discard_unused_preopened();
            app.drain_startup_messages(&cc.egui_ctx);
            app.sync_startup_window_title(cc);
            app.begin_startup_update_tasks(&cc.egui_ctx);
            Ok(Box::new(app))
        })).map_err(|error| GuiError::Eframe(error.to_string()))?;
    Ok(restarted.try_recv().ok())
}


/// With vsync, showing a frame blocks the thread that reads the input until the monitor's next refresh, so input waits for up to two of them. Without it, `animation` paces the frames.
fn native_options(viewport: egui::ViewportBuilder) -> eframe::NativeOptions {
    let mut options = eframe::NativeOptions { viewport, ..Default::default() };
    options.glow_options.vsync = false;
    options
}


#[cfg(test)]
mod tests {
    use super::*;

    fn files(a: &str, b: &str) -> OpenFiles {
        OpenFiles { a: a.into(), b: b.into(), ..OpenFiles::default() }
    }

    fn request(document: OpenDocument, canceled: bool) -> LaunchEvent {
        let (result, _rx) = std::sync::mpsc::channel();
        let flag = Arc::new(AtomicBool::new(canceled));
        LaunchEvent::Request(OpenRequest {
            document,
            completion: OpenCompletion::TabClosed { request_id: "req".to_string(), result, canceled: flag },
        })
    }

    #[test]
    fn frames_do_not_wait_for_vsync() {
        let options = native_options(egui::ViewportBuilder::default().with_title("title"));
        assert!(!options.glow_options.vsync);
        assert_eq!(options.viewport.title.as_deref(), Some("title"));
    }

    #[test]
    fn first_startup_open_matches_tab_zero_dispatch_order() {
        let mut config = config::GuiConfig::default();
        let first = files("widget.cpp", "other/widget.cpp");
        let second = files("widget.h", "other/widget.h");
        assert_eq!(first_startup_open(&[], &config), None);
        assert_eq!(first_startup_open(&[request(OpenDocument::Open(first.clone()), true), request(OpenDocument::Open(second.clone()), false)], &config), Some(second.clone()));
        assert_eq!(first_startup_open(&[request(OpenDocument::OpenDialog, false), request(OpenDocument::Open(first.clone()), false)], &config), Some(first.clone()));
        assert_eq!(first_startup_open(&[request(OpenDocument::Prefill(Vec::new(), Labels::default()), false), request(OpenDocument::Open(first.clone()), false)], &config), None);
        assert_eq!(first_startup_open(&[request(OpenDocument::OpenMany(Vec::new()), false), request(OpenDocument::Open(first.clone()), false)], &config), Some(first.clone()));

        let mut expected_ordered = vec![first.clone(), second.clone()];
        source_header::order_open_files(&mut expected_ordered);
        assert_eq!(first_startup_open(&[request(OpenDocument::OpenMany(vec![first.clone(), second.clone()]), false)], &config), expected_ordered.into_iter().next());

        config.tabs.open = vec![second.clone(), first.clone()];
        assert_eq!(first_startup_open(&[request(OpenDocument::Restore { force: false }, false)], &config), None);
        assert_eq!(first_startup_open(&[request(OpenDocument::Restore { force: true }, false)], &config), Some(second.clone()));
        config.view.restore_tabs = true;
        assert_eq!(first_startup_open(&[request(OpenDocument::Restore { force: false }, false)], &config), Some(second.clone()));

        let handoff_open = LaunchEvent::Handoff(HandoffState {
            tabs: vec![RestoredTab { document: HandoffDocument::Open(first.clone()), required_output: None, completion_group: None }],
            active: 0,
            completions: Vec::new(),
        });
        assert_eq!(first_startup_open(&[handoff_open], &config), Some(first));
        let handoff_prefill = LaunchEvent::Handoff(HandoffState {
            tabs: vec![
                RestoredTab { document: HandoffDocument::Prefill(Vec::new(), Labels::default()), required_output: None, completion_group: None },
                RestoredTab { document: HandoffDocument::Open(second), required_output: None, completion_group: None },
            ],
            active: 0,
            completions: Vec::new(),
        });
        assert_eq!(first_startup_open(&[handoff_prefill], &config), None);
    }
}
