mod about_dialog;
mod alignment_gutter;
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


/// Runs the window on the calling thread until the user closes it.
pub fn run(
    client: Client,
    new_client: impl Fn() -> std::io::Result<Client> + 'static,
    incoming: Receiver<LaunchEvent>,
    set_waker: impl FnOnce(Box<dyn Fn() + Send + Sync>),
) -> Result<Option<RestartRequest>, GuiError> {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default().with_title(app::WINDOW_TITLE).with_inner_size(app::INITIAL_WINDOW_SIZE).with_icon(icons::application()),
        ..Default::default()
    };
    let (restart, restarted) = std::sync::mpsc::channel();
    eframe::run_native(app::WINDOW_TITLE, options, Box::new(move |cc| {
            let ctx = cc.egui_ctx.clone();
            set_waker(Box::new(move || ctx.request_repaint()));
            let mut app = app::KdiffApp::new(&cc.egui_ctx, client, new_client);
            app.restore_window(cc);
            app.connect_launches(incoming, restart);
            app.receive_startup_launches(&cc.egui_ctx);
            app.begin_startup_update_tasks(&cc.egui_ctx);
            Ok(Box::new(app))
        })).map_err(|error| GuiError::Eframe(error.to_string()))?;
    Ok(restarted.try_recv().ok())
}
