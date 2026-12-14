use std::collections::VecDeque;
use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use kdiff4_protocol::engine::{Job, Progress};
use kdiff4_protocol::{
    Change, Command, CurrentRegion, Delta, ErrorKind, Event, FoldRanges, HeuristicProposal, HostEndpoint, HostMessage, HostSender, JobKind, JobProgress, ProtocolError, Request, RequestId, Response,
    SyntaxHighlights, TransportError,
};

use crate::engine_registry::EngineRegistry;
use crate::error::CoreError;
use crate::session::Session;

const WORKER_POLL_INTERVAL: Duration = Duration::from_millis(5);
const PROGRESS_INTERVAL: Duration = Duration::from_millis(50);


struct JobOutput {
    session: Option<Session>,
    result: Result<(), ProtocolError>,
}


struct ActiveJob {
    id: RequestId,
    cancel: Arc<AtomicBool>,
    done: Receiver<JobOutput>,
    handle: Option<JoinHandle<()>>,
}


impl ActiveJob {
    fn cancel_and_join(mut self) {
        self.cancel.store(true, Ordering::Release);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}


struct ProgressEmitter {
    sender: HostSender,
    cause: RequestId,
    job: JobKind,
    last: Mutex<Option<Instant>>,
}


impl ProgressEmitter {
    fn new(sender: HostSender, cause: RequestId, job: JobKind) -> Self {
        Self {
            sender,
            cause,
            job,
            last: Mutex::new(None),
        }
    }

    fn report(&self, progress: Progress) {
        let now = Instant::now();
        let mut last = self.last.lock().unwrap_or_else(PoisonError::into_inner);
        let should_send = match *last {
            None => true,
            Some(previous) => now.duration_since(previous) >= PROGRESS_INTERVAL || (progress.total > 0 && progress.done >= progress.total),
        };
        if !should_send {
            return;
        }
        *last = Some(now);
        drop(last);
        let _ = self.sender.send(HostMessage::Event(Event::Progress(JobProgress {
            cause: Some(self.cause.clone()),
            job: self.job.clone(),
            done: progress.done,
            total: progress.total,
        })));
    }
}


pub fn spawn_host(endpoint: HostEndpoint) -> io::Result<JoinHandle<()>> {
    spawn_host_with_registry(endpoint, EngineRegistry::default())
}


pub fn spawn_host_with_registry(endpoint: HostEndpoint, registry: EngineRegistry) -> io::Result<JoinHandle<()>> {
    thread::Builder::new().name("kdiff4-host".to_string()).spawn(move || run_host_with_registry(endpoint, registry))
}


/// Handles requests in arrival order until the client disconnects. Long comparison and analysis commands run on a worker thread so `Command::Cancel` can interrupt them while subsequent commands wait in arrival order.
pub fn run_host(endpoint: HostEndpoint) {
    run_host_with_registry(endpoint, EngineRegistry::default());
}


pub fn run_host_with_registry(endpoint: HostEndpoint, registry: EngineRegistry) {
    let registry = Arc::new(registry);
    let sender = endpoint.sender();
    let mut session: Option<Session> = None;
    let mut queued: VecDeque<Request> = VecDeque::new();
    let mut active: Option<ActiveJob> = None;
    loop {
        if let Some(job) = active.as_mut() {
            let mut disconnected = false;
            loop {
                match endpoint.try_recv() {
                    Ok(Some(request)) => {
                        if matches!(request.command, Command::Cancel) {
                            log::debug!("host: cancel {:?}", job.id);
                            job.cancel.store(true, Ordering::Release);
                            if sender.send(HostMessage::Response(Response { id: request.id, result: Ok(()) })).is_err() {
                                disconnected = true;
                                break;
                            }
                        } else {
                            queued.push_back(request);
                        }
                    }
                    Ok(None) => break,
                    Err(TransportError::Disconnected) => {
                        disconnected = true;
                        break;
                    }
                }
            }
            if disconnected {
                if let Some(job) = active.take() {
                    job.cancel_and_join();
                }
                break;
            }
            match job.done.recv_timeout(WORKER_POLL_INTERVAL) {
                Ok(output) => {
                    let mut job = active.take().expect("Host: active job vanished");
                    if let Some(handle) = job.handle.take() {
                        let _ = handle.join();
                    }
                    session = output.session;
                    log_result(&job.id, &output.result);
                    if sender.send(HostMessage::Response(Response { id: job.id, result: output.result })).is_err() {
                        break;
                    }
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => {
                    let mut job = active.take().expect("Host: active job vanished");
                    if let Some(handle) = job.handle.take() {
                        let _ = handle.join();
                    }
                    log::error!("host: worker for request {:?} panicked", job.id);
                    let result = Err(ProtocolError {
                        kind: ErrorKind::Engine,
                        message: "comparison worker stopped unexpectedly".to_string(),
                    });
                    if sender.send(HostMessage::Response(Response { id: job.id, result })).is_err() {
                        break;
                    }
                }
            }
            continue;
        }
        let Some(request) = queued.pop_front().or_else(|| endpoint.recv()) else {
            break;
        };
        log::debug!("host: request {:?}", request.id);
        if matches!(request.command, Command::Cancel) {
            if sender.send(HostMessage::Response(Response { id: request.id, result: Ok(()) })).is_err() {
                break;
            }
            continue;
        }
        if let Some(kind) = job_kind(&request.command) {
            let cancel = Arc::new(AtomicBool::new(false));
            let (done_tx, done_rx) = mpsc::channel();
            let mut owned_session = session.take();
            let worker_registry = registry.clone();
            let worker_sender = sender.clone();
            let worker_cancel = cancel.clone();
            let id = request.id.clone();
            let command = request.command;
            let spawned = thread::Builder::new().name("kdiff4-job".to_string()).spawn(move || {
                let emitter = ProgressEmitter::new(worker_sender.clone(), id.clone(), kind);
                let progress = |progress: Progress| emitter.report(progress);
                let job = Job::new(&worker_cancel, &progress);
                let result = handle_heavy(&worker_sender, &worker_registry, &mut owned_session, id, command, &job);
                let _ = done_tx.send(JobOutput { session: owned_session, result });
            });
            match spawned {
                Ok(handle) => {
                    active = Some(ActiveJob {
                        id: request.id,
                        cancel,
                        done: done_rx,
                        handle: Some(handle),
                    });
                }
                Err(error) => {
                    log::error!("host: failed to spawn worker thread for request {:?}: {error}", request.id);
                    let result = Err(ProtocolError {
                        kind: ErrorKind::Engine,
                        message: format!("cannot start worker thread: {error}"),
                    });
                    if sender.send(HostMessage::Response(Response { id: request.id, result })).is_err() {
                        break;
                    }
                }
            }
            continue;
        }
        let result = handle_inline(&sender, &registry, &mut session, request.id.clone(), request.command);
        log_result(&request.id, &result);
        if sender.send(HostMessage::Response(Response { id: request.id, result })).is_err() {
            break;
        }
    }
    log::debug!("host: client disconnected");
}


fn log_result(id: &RequestId, result: &Result<(), ProtocolError>) {
    if let Err(error) = result {
        if error.kind == ErrorKind::Canceled {
            log::info!("host: request {id:?} canceled");
        } else {
            log::warn!("host: request {id:?} failed: {error}");
        }
    }
}


fn job_kind(command: &Command) -> Option<JobKind> {
    match command {
        Command::Open(_) => Some(JobKind::Open),
        Command::LoadSource { .. } | Command::Reload { .. } => Some(JobKind::Reload),
        Command::SetComparisonOptions(_) | Command::ApplyAlignments { .. } | Command::ApplyHeuristicAlignments { .. } => Some(JobKind::Compare),
        Command::ProposeHeuristicAlignments { .. } => Some(JobKind::Heuristics),
        Command::FindFoldRanges { .. } => Some(JobKind::FoldRanges),
        Command::FindSyntaxHighlights { .. } => Some(JobKind::SyntaxHighlights),
        _ => None,
    }
}


/// Runs heavy comparison, reload, heuristic, folding, or syntax highlighting commands on a worker thread with cancellation and progress.
fn handle_heavy(
    sender: &HostSender,
    registry: &EngineRegistry,
    session: &mut Option<Session>,
    id: RequestId,
    command: Command,
    job: &Job<'_>,
) -> Result<(), ProtocolError> {
    match command {
        Command::Open(files) => {
            let opened = Session::open_with_job(&files, registry.default_engine(), job)?;
            log::info!(
                "host: opened A {}, B {}, C {}, output {}",
                files.a.display(),
                files.b.display(),
                describe(files.c.as_deref()),
                describe(files.output.as_deref())
            );
            let _ = sender.send(HostMessage::Event(Event::Snapshot(opened.snapshot())));
            *session = Some(opened);
            Ok(())
        }
        Command::LoadSource { document, path } => {
            let active = active(session)?;
            active.load_source_with_job(document.clone(), &path, registry.default_engine(), job)?;
            log::info!("host: reloaded {} from {}", document.letter(), path.display());
            let _ = sender.send(HostMessage::Event(Event::Snapshot(active.snapshot())));
            Ok(())
        }
        Command::Reload { confirmed } => {
            let active = active(session)?;
            active.reload_with_job(confirmed, registry.default_engine(), job)?;
            log::info!("host: reloaded all source documents");
            let _ = sender.send(HostMessage::Event(Event::Snapshot(active.snapshot())));
            Ok(())
        }
        Command::SetComparisonOptions(options) => {
            let active = active(session)?;
            active.set_comparison_options_with_job(options.clone(), registry.default_engine(), job)?;
            log::info!("host: comparison options set to {options:?}");
            let _ = sender.send(HostMessage::Event(Event::Snapshot(active.snapshot())));
            Ok(())
        }
        Command::ApplyAlignments { confirmed } => {
            let active = active(session)?;
            if active.apply_alignments_with_job(confirmed, registry.default_engine(), job)? {
                log::info!("host: alignments applied");
                let _ = sender.send(HostMessage::Event(Event::Snapshot(active.snapshot())));
            }
            Ok(())
        }
        Command::ProposeHeuristicAlignments { language, options, within } => {
            let proposal = active(session)?.propose_heuristic_alignments_with_job(&language, &options, within, job)?;
            log::info!("host: Heuristics Alignment proposes {} alignments for {language}", proposal.matches.len());
            let _ = sender.send(HostMessage::Event(Event::HeuristicProposal(HeuristicProposal { cause: Some(id), ..proposal })));
            Ok(())
        }
        Command::FindFoldRanges { language, documents } => {
            let active = active(session)?;
            let documents = active.fold_ranges_with_job(&language, &documents, job)?;
            let found = FoldRanges {
                cause: Some(id),
                revision: active.revision(),
                documents,
            };
            let _ = sender.send(HostMessage::Event(Event::FoldRanges(found)));
            Ok(())
        }
        Command::FindSyntaxHighlights { language, documents } => {
            let active = active(session)?;
            let documents = active.syntax_highlights_with_job(&language, &documents, job)?;
            let found = SyntaxHighlights {
                cause: Some(id),
                revision: active.revision(),
                documents,
            };
            let _ = sender.send(HostMessage::Event(Event::SyntaxHighlights(found)));
            Ok(())
        }
        Command::ApplyHeuristicAlignments { alignments, confirmed, within } => {
            let active = active(session)?;
            if active.apply_heuristic_alignments_with_job(&alignments, within, confirmed, registry.default_engine(), job)? {
                log::info!("host: {} heuristic alignments applied", alignments.len());
                let _ = sender.send(HostMessage::Event(Event::Snapshot(active.snapshot())));
                return Ok(());
            }
            let change = active.alignment_marks_change();
            send_delta(sender, active.revision(), id, change);
            Ok(())
        }
        other => handle_inline(sender, registry, session, id, other),
    }
}


/// Events are sent before the response, so a client sees the new state when its request completes. A disconnected client is noticed when the response is sent.
fn handle_inline(sender: &HostSender, registry: &EngineRegistry, session: &mut Option<Session>, id: RequestId, command: Command) -> Result<(), ProtocolError> {
    let change = match command {
        Command::Undo => match active(session)?.undo()? {
            Some(change) => change,
            None => return Ok(()),
        },
        Command::Redo => match active(session)?.redo()? {
            Some(change) => change,
            None => return Ok(()),
        },
        Command::Resync => {
            let _ = sender.send(HostMessage::Event(Event::Snapshot(active(session)?.snapshot())));
            return Ok(());
        }
        Command::Navigate {
            base,
            from,
            to,
            include_alignments,
        } => {
            let active = active(session)?;
            if let Some(region) = active.navigate(&base, from, to, include_alignments)? {
                log::debug!("host: navigated {to:?} to region {region}");
                send_current(sender, active, id);
            }
            return Ok(());
        }
        Command::SetCurrentRegion { base, region } => {
            let active = active(session)?;
            active.set_current_region(&base, region)?;
            send_current(sender, active, id);
            return Ok(());
        }
        Command::MarkAlignment { document, lines } => active(session)?.mark_alignment(document, lines)?,
        Command::MarkFunctionAlignment { document, line, language } => active(session)?.mark_function_alignment(document, line, &language)?,
        Command::RemoveAlignmentMark { document, number } => active(session)?.remove_alignment_mark(document, number)?,
        Command::SetAlignmentMarkLines { document, number, lines } => active(session)?.set_alignment_mark_lines(document, number, lines)?,
        Command::RenumberAlignmentMark { document, number, to } => active(session)?.renumber_alignment_mark(document, number, to)?,
        Command::PlaceAlignment { number, slot } => active(session)?.place_alignment(number, slot)?,
        Command::ClearAlignmentMarks => match active(session)?.clear_alignment_marks() {
            Some(change) => change,
            None => return Ok(()),
        },
        Command::EditOutput(edit) => active(session)?.edit_output(&edit, registry.default_engine())?,
        Command::ReplaceInOutput { base, replacements } => match active(session)?.replace_in_output(&base, &replacements, registry.default_engine())? {
            Some(change) => change,
            None => return Ok(()),
        },
        Command::SetChoice { base, region, choice } => active(session)?.set_choice(&base, region, choice)?,
        Command::ChooseForUnresolved { base, document } => match active(session)?.choose_for_unresolved(&base, document)? {
            Some(change) => change,
            None => return Ok(()),
        },
        Command::ChooseEverywhere { base, document, confirmed } => match active(session)?.choose_everywhere(&base, document, confirmed, registry.default_engine())? {
            Some(change) => change,
            None => return Ok(()),
        },
        Command::SetOutputPath(path) => active(session)?.set_output_path(path)?,
        Command::SetOutputEol(eol) => active(session)?.set_output_eol(eol)?,
        Command::Save => active(session)?.save()?,
        Command::SaveAs(path) => active(session)?.save_as(&path)?,
        Command::Cancel => return Ok(()),
        Command::Open(_)
        | Command::LoadSource { .. }
        | Command::Reload { .. }
        | Command::SetComparisonOptions(_)
        | Command::ApplyAlignments { .. }
        | Command::ProposeHeuristicAlignments { .. }
        | Command::FindFoldRanges { .. }
        | Command::FindSyntaxHighlights { .. }
        | Command::ApplyHeuristicAlignments { .. } => unreachable!("Host: heavy command routed to inline handler"),
    };
    let revision = active(session)?.revision();
    send_delta(sender, revision, id, change);
    Ok(())
}


fn send_delta(sender: &HostSender, revision: kdiff4_protocol::Revision, id: RequestId, change: Change) {
    match &change {
        Change::OutputPathChanged(path) => log::info!("host: output path set to {}", describe(path.as_deref())),
        Change::OutputSaved(path) => log::info!("host: saved output to {}", path.display()),
        Change::OutputEolChanged(eol) => log::info!("host: output line ending set to {eol:?}"),
        Change::AlignmentsChanged(alignments) => log::debug!("host: {} alignment marks, changed {}, revision {}", alignments.marks.len(), alignments.changed, revision.0),
        Change::OutputEdited { range, text, merge, .. } => log::debug!(
            "host: output bytes {range:?} replaced by {} bytes, regions {}..{} by {}, revision {}",
            text.len(),
            merge.at,
            merge.at + merge.removed,
            merge.regions.len(),
            revision.0
        ),
    }
    let _ = sender.send(HostMessage::Event(Event::Delta(Delta {
        revision,
        cause: Some(id),
        change,
    })));
}


fn send_current(sender: &HostSender, session: &Session, id: RequestId) {
    let current = CurrentRegion {
        revision: session.revision(),
        region: session.current_region(),
        cause: Some(id),
    };
    let _ = sender.send(HostMessage::Event(Event::CurrentRegion(current)));
}


fn describe(path: Option<&std::path::Path>) -> String {
    path.map(|path| path.display().to_string()).unwrap_or_else(|| "none".to_string())
}


fn active(session: &mut Option<Session>) -> Result<&mut Session, CoreError> {
    session.as_mut().ok_or(CoreError::NoSession)
}
