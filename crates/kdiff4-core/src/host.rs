use std::collections::VecDeque;
use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, TryRecvError};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use kdiff4_protocol::engine::{EngineError, Job, Progress};
use kdiff4_protocol::{
    AiModel, Change, CharDiffsUpdate, Command, CurrentRegion, Delta, ErrorKind, Event, FoldRanges, HeuristicProposal, HostEndpoint, HostMessage, HostSender, JobKind, JobProgress, ProtocolError,
    Request, RequestId, Response, Revision, Scopes, SyntaxHighlights, TransportError,
};

use crate::ai::{AiError, AiService};
use crate::ai::resolve::{self, AiResolveWork, ResolveOutcome};
use crate::engine_registry::EngineRegistry;
use crate::error::CoreError;
use crate::session::{AnalysisWork, CharDiffMode, CharDiffWork, HeuristicWork, Session};

const WORKER_POLL_INTERVAL: Duration = Duration::from_millis(5);
const PROGRESS_INTERVAL: Duration = Duration::from_millis(50);
const CHAR_DIFF_DRAIN_INTERVAL: Duration = Duration::from_millis(50);


struct JobOutput {
    session: Option<Session>,
    result: Result<(), ProtocolError>,
    char_diff_work: Option<CharDiffWork>,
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


struct CharDiffJob {
    snapshot_revision: Revision,
    cancel: Arc<AtomicBool>,
    updates: Receiver<CharDiffsUpdate>,
    handle: Option<JoinHandle<()>>,
}


impl CharDiffJob {
    fn cancel_and_join(mut self) {
        self.cancel.store(true, Ordering::Release);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}


enum AnalysisKind {
    FoldRanges,
    SyntaxHighlights,
    Scopes,
}


impl AnalysisKind {
    fn job_kind(&self) -> JobKind {
        match self {
            AnalysisKind::FoldRanges => JobKind::FoldRanges,
            AnalysisKind::SyntaxHighlights => JobKind::SyntaxHighlights,
            AnalysisKind::Scopes => JobKind::Scopes,
        }
    }
}


struct AnalysisRequest {
    id: RequestId,
    kind: AnalysisKind,
    work: AnalysisWork,
    cancel: Arc<AtomicBool>,
}


struct AnalysisJob {
    sender: Option<mpsc::Sender<AnalysisRequest>>,
    cancel: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}


impl AnalysisJob {
    fn cancel_and_join(mut self) {
        self.cancel.store(true, Ordering::Release);
        drop(self.sender.take());
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}


/// What the AI worker of a tab does while the session stays in use.
enum AiWork {
    Resolve(AiResolveWork),
    Heuristics(HeuristicWork),
}


impl AiWork {
    fn job_kind(&self) -> JobKind {
        match self {
            AiWork::Resolve(_) => JobKind::AiResolve,
            AiWork::Heuristics(_) => JobKind::Heuristics,
        }
    }

    fn run(&self, ai: &AiService, model: AiModel, job: &Job<'_>) -> Result<AiOutcome, CoreError> {
        match self {
            AiWork::Resolve(work) => {
                let endpoint = ai.ensure_loaded(model, job.cancel_flag())?;
                let outcome = resolve::run(ai, &endpoint, work, job)?;
                Ok(AiOutcome::Resolved { requested: work.targets.len(), outcome })
            }
            AiWork::Heuristics(work) => work.propose_with_ai(ai, model, job).map(AiOutcome::Proposed),
        }
    }
}


enum AiOutcome {
    Resolved { requested: usize, outcome: ResolveOutcome },
    Proposed(HeuristicProposal),
}


struct AiJob {
    id: RequestId,
    cancel: Arc<AtomicBool>,
    done: Receiver<Result<AiOutcome, CoreError>>,
    handle: Option<JoinHandle<()>>,
}


impl AiJob {
    /// Stops the worker and answers the request it was working on.
    fn cancel_and_respond(mut self, sender: &HostSender) -> Result<(), TransportError> {
        self.cancel.store(true, Ordering::Release);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
        let result = Err(ProtocolError::from(CoreError::from(AiError::Canceled)));
        log_result(&self.id, &result);
        sender.send(HostMessage::Response(Response { id: self.id, result }))
    }
}


fn cancel_background_jobs(char_diff_job: &mut Option<CharDiffJob>, analysis_job: &mut Option<AnalysisJob>, ai_job: &mut Option<AiJob>, sender: &HostSender) {
    if let Some(job) = analysis_job.take() {
        job.cancel_and_join();
    }
    if let Some(job) = ai_job.take() {
        let _ = job.cancel_and_respond(sender);
    }
    if let Some(job) = char_diff_job.take() {
        job.cancel_and_join();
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
    spawn_host_with_ai(endpoint, EngineRegistry::default(), AiService::new())
}


pub fn spawn_host_with_registry(endpoint: HostEndpoint, registry: EngineRegistry) -> io::Result<JoinHandle<()>> {
    spawn_host_with_ai(endpoint, registry, AiService::new())
}


pub fn spawn_host_with_ai(endpoint: HostEndpoint, registry: EngineRegistry, ai: AiService) -> io::Result<JoinHandle<()>> {
    thread::Builder::new().name("kdiff4-host".to_string()).spawn(move || run_host_with_ai(endpoint, registry, ai))
}


/// Handles requests in arrival order until the client disconnects. Long comparison commands run on a worker thread so `Command::Cancel` can interrupt them while subsequent commands wait in arrival order. Fold-range and syntax-highlight analysis run on a separate cancelable worker thread without blocking inline commands. AI resolution runs on its own cancelable worker thread so editing and navigation stay responsive. Large comparisons stream character-level diffs in the background after sending `Snapshot`.
pub fn run_host(endpoint: HostEndpoint) {
    run_host_with_ai(endpoint, EngineRegistry::default(), AiService::new());
}


pub fn run_host_with_registry(endpoint: HostEndpoint, registry: EngineRegistry) {
    run_host_with_ai(endpoint, registry, AiService::new());
}


pub fn run_host_with_ai(endpoint: HostEndpoint, registry: EngineRegistry, ai: AiService) {
    run_host_loop(endpoint, registry, ai, None);
}


fn run_host_loop(endpoint: HostEndpoint, registry: EngineRegistry, ai: AiService, mut session: Option<Session>) {
    let registry = Arc::new(registry);
    let sender = endpoint.sender();
    ai.subscribe(sender.clone());
    let mut queued: VecDeque<Request> = VecDeque::new();
    let mut active: Option<ActiveJob> = None;
    let mut char_diff_job: Option<CharDiffJob> = None;
    let mut analysis_job: Option<AnalysisJob> = None;
    let mut ai_job: Option<AiJob> = None;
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
                        } else if let Some(result) = control_ai(&ai, &request.command, &sender) {
                            log_result(&request.id, &result);
                            if sender.send(HostMessage::Response(Response { id: request.id, result })).is_err() {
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
                cancel_background_jobs(&mut char_diff_job, &mut analysis_job, &mut ai_job, &sender);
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
                        cancel_background_jobs(&mut char_diff_job, &mut analysis_job, &mut ai_job, &sender);
                        break;
                    }
                    if char_diff_job.is_none() {
                        let work = output
                            .char_diff_work
                            .or_else(|| session.as_ref().and_then(|session| session.char_diff_work(registry.default_engine())));
                        if let Some(work) = work {
                            char_diff_job = spawn_char_diff_job(work, registry.clone(), sender.clone());
                        }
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
                        cancel_background_jobs(&mut char_diff_job, &mut analysis_job, &mut ai_job, &sender);
                        break;
                    }
                }
            }
            continue;
        }
        drain_char_diffs(&mut char_diff_job, &mut session);
        if poll_ai_job(&registry, &mut ai_job, &mut session, &sender).is_err() {
            cancel_background_jobs(&mut char_diff_job, &mut analysis_job, &mut ai_job, &sender);
            break;
        }
        let request = match queued.pop_front() {
            Some(request) => request,
            None if ai_job.is_some() => match endpoint.recv_timeout(WORKER_POLL_INTERVAL) {
                Ok(Some(request)) => request,
                Ok(None) => continue,
                Err(TransportError::Disconnected) => {
                    cancel_background_jobs(&mut char_diff_job, &mut analysis_job, &mut ai_job, &sender);
                    break;
                }
            },
            None if char_diff_job.is_some() => match endpoint.recv_timeout(CHAR_DIFF_DRAIN_INTERVAL) {
                Ok(Some(request)) => request,
                Ok(None) => continue,
                Err(TransportError::Disconnected) => {
                    cancel_background_jobs(&mut char_diff_job, &mut analysis_job, &mut ai_job, &sender);
                    break;
                }
            },
            None => match endpoint.recv() {
                Some(request) => request,
                None => break,
            },
        };
        drain_char_diffs(&mut char_diff_job, &mut session);
        if poll_ai_job(&registry, &mut ai_job, &mut session, &sender).is_err() {
            cancel_background_jobs(&mut char_diff_job, &mut analysis_job, &mut ai_job, &sender);
            break;
        }
        log::debug!("host: request {:?}", request.id);
        if matches!(request.command, Command::Cancel) {
            if let Some(job) = ai_job.take() {
                log::debug!("host: cancel AI worker");
                if job.cancel_and_respond(&sender).is_err() {
                    cancel_background_jobs(&mut char_diff_job, &mut analysis_job, &mut ai_job, &sender);
                    break;
                }
            }
            if let Some(job) = analysis_job.take() {
                log::debug!("host: cancel analysis worker");
                job.cancel_and_join();
            }
            if sender.send(HostMessage::Response(Response { id: request.id, result: Ok(()) })).is_err() {
                cancel_background_jobs(&mut char_diff_job, &mut analysis_job, &mut ai_job, &sender);
                break;
            }
            continue;
        }
        if let Some(result) = control_ai(&ai, &request.command, &sender) {
            log_result(&request.id, &result);
            if sender.send(HostMessage::Response(Response { id: request.id, result })).is_err() {
                cancel_background_jobs(&mut char_diff_job, &mut analysis_job, &mut ai_job, &sender);
                break;
            }
            continue;
        }
        if uses_ai(&request.command) {
            if ai_job.is_some() {
                let result = Err(ProtocolError {
                    kind: ErrorKind::InvalidRequest,
                    message: "AI is already working in this tab".to_string(),
                });
                log_result(&request.id, &result);
                if sender.send(HostMessage::Response(Response { id: request.id, result })).is_err() {
                    cancel_background_jobs(&mut char_diff_job, &mut analysis_job, &mut ai_job, &sender);
                    break;
                }
                continue;
            }
            let (prepared, model) = match (session.as_ref(), request.command) {
                (None, _) => (Err(CoreError::NoSession), AiModel::default()),
                (Some(session), Command::ResolveConflictWithAi { base, region, language, model }) => (session.ai_resolve_work(&base, Some(region), &language).map(AiWork::Resolve), model),
                (Some(session), Command::ResolveAllConflictsWithAi { base, language, model }) => (session.ai_resolve_work(&base, None, &language).map(AiWork::Resolve), model),
                (Some(session), Command::ProposeHeuristicAlignments { language, options, within, model }) => (session.heuristic_work(&language, &options, within).map(AiWork::Heuristics), model),
                _ => unreachable!("Host: unexpected AI command"),
            };
            let prepared = prepared.map_err(ProtocolError::from);
            match prepared {
                Ok(AiWork::Resolve(work)) if work.targets.is_empty() => {
                    if sender.send(HostMessage::Response(Response { id: request.id, result: Ok(()) })).is_err() {
                        cancel_background_jobs(&mut char_diff_job, &mut analysis_job, &mut ai_job, &sender);
                        break;
                    }
                }
                Ok(work) => match spawn_ai_job(request.id.clone(), work, ai.clone(), model, sender.clone()) {
                    Ok(job) => ai_job = Some(job),
                    Err(error) => {
                        log_result(&request.id, &Err(error.clone()));
                        if sender.send(HostMessage::Response(Response { id: request.id, result: Err(error) })).is_err() {
                            cancel_background_jobs(&mut char_diff_job, &mut analysis_job, &mut ai_job, &sender);
                            break;
                        }
                    }
                },
                Err(error) => {
                    log_result(&request.id, &Err(error.clone()));
                    if sender.send(HostMessage::Response(Response { id: request.id, result: Err(error) })).is_err() {
                        cancel_background_jobs(&mut char_diff_job, &mut analysis_job, &mut ai_job, &sender);
                        break;
                    }
                }
            }
            continue;
        }
        if matches!(request.command, Command::Resync) {
            let restart_char_diffs = char_diff_job
                .as_ref()
                .is_some_and(|job| session.as_ref().is_some_and(|session| session.revision() != job.snapshot_revision));
            if restart_char_diffs {
                if let Some(job) = char_diff_job.take() {
                    job.cancel_and_join();
                }
                if let Some(active_session) = session.as_mut() {
                    active_session.sync_comparison_revision();
                }
            }
            let result = handle_inline(&sender, &registry, &mut session, request.id.clone(), request.command);
            log_result(&request.id, &result);
            if sender.send(HostMessage::Response(Response { id: request.id, result })).is_err() {
                cancel_background_jobs(&mut char_diff_job, &mut analysis_job, &mut ai_job, &sender);
                break;
            }
            if restart_char_diffs
                && let Some(work) = session.as_ref().and_then(|session| session.char_diff_work(registry.default_engine()))
            {
                char_diff_job = spawn_char_diff_job(work, registry.clone(), sender.clone());
            }
            continue;
        }
        if let Some(analysis_kind) = analysis_kind(&request.command) {
            let result = match session.as_ref() {
                Some(active_session) => {
                    let (language, documents) = match request.command {
                        Command::FindFoldRanges { language, documents } => (language, documents),
                        Command::FindSyntaxHighlights { language, documents } => (language, documents),
                        Command::FindScopes { language, documents } => (language, documents),
                        _ => unreachable!("Host: non-analysis command routed to analysis handler"),
                    };
                    let work = active_session.analysis_work(&language, &documents);
                    enqueue_analysis(&mut analysis_job, request.id.clone(), analysis_kind, work, &sender)
                }
                None => Err(ProtocolError::from(CoreError::NoSession)),
            };
            if let Err(error) = result {
                log_result(&request.id, &Err(error.clone()));
                if sender.send(HostMessage::Response(Response { id: request.id, result: Err(error) })).is_err() {
                    cancel_background_jobs(&mut char_diff_job, &mut analysis_job, &mut ai_job, &sender);
                    break;
                }
            }
            continue;
        }
        if let Some(kind) = job_kind(&request.command) {
            if replaces_comparison(&request.command) {
                cancel_background_jobs(&mut char_diff_job, &mut analysis_job, &mut ai_job, &sender);
            }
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
                let (result, char_diff_work) = match handle_heavy(&worker_sender, &worker_registry, &mut owned_session, id, command, &job) {
                    Ok(work) => (Ok(()), work),
                    Err(error) => (Err(error), None),
                };
                let _ = done_tx.send(JobOutput {
                    session: owned_session,
                    result,
                    char_diff_work,
                });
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
                        cancel_background_jobs(&mut char_diff_job, &mut analysis_job, &mut ai_job, &sender);
                        break;
                    }
                }
            }
            continue;
        }
        let result = handle_inline(&sender, &registry, &mut session, request.id.clone(), request.command);
        log_result(&request.id, &result);
        if sender.send(HostMessage::Response(Response { id: request.id, result })).is_err() {
            cancel_background_jobs(&mut char_diff_job, &mut analysis_job, &mut ai_job, &sender);
            break;
        }
    }
    cancel_background_jobs(&mut char_diff_job, &mut analysis_job, &mut ai_job, &sender);
    log::debug!("host: client disconnected");
}


/// Handles the commands that switch the AI model on and off, which don't touch the session. Returns `None` for any other command.
fn control_ai(ai: &AiService, command: &Command, sender: &HostSender) -> Option<Result<(), ProtocolError>> {
    match command {
        Command::LoadAi { model, download } => return Some(ai.start_load(*model, *download).map_err(|error| CoreError::from(error).into())),
        Command::UnloadAi => ai.unload(),
        Command::QueryAiStatus => {
            let _ = sender.send(HostMessage::Event(Event::AiStatus(ai.status())));
        }
        _ => return None,
    }
    Some(Ok(()))
}


fn spawn_ai_job(
    id: RequestId,
    work: AiWork,
    ai: AiService,
    model: AiModel,
    sender: HostSender,
) -> Result<AiJob, ProtocolError> {
    let cancel = Arc::new(AtomicBool::new(false));
    let worker_cancel = cancel.clone();
    let worker_id = id.clone();
    let (done_tx, done_rx) = mpsc::channel();
    let spawned = thread::Builder::new().name("kdiff4-ai".to_string()).spawn(move || {
        let emitter = ProgressEmitter::new(sender, worker_id, work.job_kind());
        let progress = |progress: Progress| emitter.report(progress);
        let job = Job::new(&worker_cancel, &progress);
        let _ = done_tx.send(work.run(&ai, model, &job));
    });
    match spawned {
        Ok(handle) => Ok(AiJob { id, cancel, done: done_rx, handle: Some(handle) }),
        Err(error) => Err(ProtocolError {
            kind: ErrorKind::Engine,
            message: format!("cannot start AI worker thread: {error}"),
        }),
    }
}


fn poll_ai_job(registry: &EngineRegistry, ai_job: &mut Option<AiJob>, session: &mut Option<Session>, sender: &HostSender) -> Result<(), ()> {
    let outcome = match ai_job.as_ref() {
        Some(job) => match job.done.try_recv() {
            Ok(result) => result,
            Err(TryRecvError::Empty) => return Ok(()),
            Err(TryRecvError::Disconnected) => Err(CoreError::Ai("AI worker stopped unexpectedly".to_string())),
        },
        None => return Ok(()),
    };
    let mut job = ai_job.take().expect("Host: AI job vanished");
    if let Some(handle) = job.handle.take() {
        let _ = handle.join();
    }
    let result = outcome
        .and_then(|outcome| match outcome {
            AiOutcome::Resolved { requested, outcome } => {
                let active_session = session.as_mut().ok_or(CoreError::NoSession)?;
                let (change, skipped) = active_session.apply_ai_resolutions(&outcome.resolved, registry.default_engine())?;
                if let Some(change) = change {
                    send_delta(sender, active_session.revision(), job.id.clone(), change);
                }
                check_all_resolved(requested, skipped, &outcome.failures)
            }
            AiOutcome::Proposed(proposal) => {
                send_proposal(sender, job.id.clone(), proposal);
                Ok(())
            }
        })
        .map_err(ProtocolError::from);
    log_result(&job.id, &result);
    sender.send(HostMessage::Response(Response { id: job.id, result })).map_err(|_| ())
}


fn send_proposal(sender: &HostSender, id: RequestId, proposal: HeuristicProposal) {
    log::info!("host: Heuristics Alignment proposes {} alignments", proposal.matches.len());
    let _ = sender.send(HostMessage::Event(Event::HeuristicProposal(HeuristicProposal { cause: Some(id), ..proposal })));
}


/// An error that says what is still unresolved, unless AI resolved every one of the `requested` conflicts.
fn check_all_resolved(requested: usize, skipped: usize, failures: &[String]) -> Result<(), CoreError> {
    let left = skipped + failures.len();
    if left == 0 {
        return Ok(());
    }
    let reason = failures.first().map_or("the conflict was changed while AI was working on it", String::as_str);
    Err(CoreError::Ai(if requested == 1 { reason.to_string() } else { format!("{left} of {requested} conflicts left unresolved: {reason}") }))
}


fn enqueue_analysis(analysis_job: &mut Option<AnalysisJob>, id: RequestId, kind: AnalysisKind, work: AnalysisWork, sender: &HostSender) -> Result<(), ProtocolError> {
    let needs_spawn = match analysis_job.as_ref() {
        Some(job) => job.sender.is_none() || job.handle.as_ref().is_none_or(JoinHandle::is_finished),
        None => true,
    };
    if needs_spawn {
        if let Some(old) = analysis_job.take() {
            old.cancel_and_join();
        }
        *analysis_job = Some(spawn_analysis_job(sender.clone())?);
    }
    let job = analysis_job.as_ref().expect("Host: analysis job missing");
    let request = AnalysisRequest {
        id,
        kind,
        work,
        cancel: job.cancel.clone(),
    };
    let tx = job.sender.as_ref().expect("Host: analysis channel missing");
    if tx.send(request).is_err() {
        return Err(ProtocolError {
            kind: ErrorKind::Engine,
            message: "analysis worker stopped unexpectedly".to_string(),
        });
    }
    Ok(())
}


fn spawn_analysis_job(sender: HostSender) -> Result<AnalysisJob, ProtocolError> {
    let (tx, rx) = mpsc::channel::<AnalysisRequest>();
    let cancel = Arc::new(AtomicBool::new(false));
    let spawned = thread::Builder::new().name("kdiff4-analysis".to_string()).spawn(move || {
        while let Ok(request) = rx.recv() {
            if request.cancel.load(Ordering::Acquire) {
                let result = Err(ProtocolError::from(CoreError::Engine(EngineError::Canceled)));
                log_result(&request.id, &result);
                if sender.send(HostMessage::Response(Response { id: request.id, result })).is_err() {
                    break;
                }
                continue;
            }
            let emitter = ProgressEmitter::new(sender.clone(), request.id.clone(), request.kind.job_kind());
            let progress = |progress: Progress| emitter.report(progress);
            let job = Job::new(&request.cancel, &progress);
            let result = match request.kind {
                AnalysisKind::FoldRanges => request.work.fold_ranges(&job).map(|documents| {
                    if !request.cancel.load(Ordering::Acquire) {
                        let found = FoldRanges {
                            cause: Some(request.id.clone()),
                            revision: request.work.revision.clone(),
                            documents,
                        };
                        let _ = sender.send(HostMessage::Event(Event::FoldRanges(found)));
                    }
                }),
                AnalysisKind::SyntaxHighlights => request.work.syntax_highlights(&job).map(|documents| {
                    if !request.cancel.load(Ordering::Acquire) {
                        let found = SyntaxHighlights {
                            cause: Some(request.id.clone()),
                            revision: request.work.revision.clone(),
                            documents,
                        };
                        let _ = sender.send(HostMessage::Event(Event::SyntaxHighlights(found)));
                    }
                }),
                AnalysisKind::Scopes => request.work.scopes(&job).map(|documents| {
                    if !request.cancel.load(Ordering::Acquire) {
                        let found = Scopes {
                            cause: Some(request.id.clone()),
                            revision: request.work.revision.clone(),
                            documents,
                        };
                        let _ = sender.send(HostMessage::Event(Event::Scopes(found)));
                    }
                }),
            };
            let result = if request.cancel.load(Ordering::Acquire) {
                Err(ProtocolError::from(CoreError::Engine(EngineError::Canceled)))
            } else {
                result.map_err(ProtocolError::from)
            };
            log_result(&request.id, &result);
            if sender.send(HostMessage::Response(Response { id: request.id, result })).is_err() {
                break;
            }
        }
    });
    match spawned {
        Ok(handle) => Ok(AnalysisJob {
            sender: Some(tx),
            cancel,
            handle: Some(handle),
        }),
        Err(error) => {
            log::error!("host: failed to spawn analysis worker thread: {error}");
            Err(ProtocolError {
                kind: ErrorKind::Engine,
                message: format!("cannot start analysis worker thread: {error}"),
            })
        }
    }
}


fn spawn_char_diff_job(work: CharDiffWork, registry: Arc<EngineRegistry>, sender: HostSender) -> Option<CharDiffJob> {
    let snapshot_revision = work.snapshot_revision.clone();
    let cancel = Arc::new(AtomicBool::new(false));
    let worker_cancel = cancel.clone();
    let (host_tx, host_rx) = mpsc::channel();
    let spawned = thread::Builder::new().name("kdiff4-char-diff".to_string()).spawn(move || {
        work.compute(registry.default_engine(), &worker_cancel, |update| {
            let _ = host_tx.send(update.clone());
            let _ = sender.send(HostMessage::Event(Event::CharDiffs(update)));
        });
    });
    match spawned {
        Ok(handle) => Some(CharDiffJob {
            snapshot_revision,
            cancel,
            updates: host_rx,
            handle: Some(handle),
        }),
        Err(error) => {
            log::warn!("host: failed to spawn background char-diff worker: {error}");
            None
        }
    }
}


fn drain_char_diffs(char_diff_job: &mut Option<CharDiffJob>, session: &mut Option<Session>) {
    let Some(job) = char_diff_job.as_mut() else {
        return;
    };
    let mut finished = false;
    loop {
        match job.updates.try_recv() {
            Ok(update) => {
                let complete = update.complete;
                if let Some(active) = session.as_mut() {
                    active.apply_char_diffs(&update);
                }
                if complete {
                    finished = true;
                    break;
                }
            }
            Err(TryRecvError::Empty) => break,
            Err(TryRecvError::Disconnected) => {
                finished = true;
                break;
            }
        }
    }
    if finished && let Some(mut job) = char_diff_job.take() {
        if let Some(handle) = job.handle.take() {
            let _ = handle.join();
        }
    }
}


/// The command waits for the AI model, so it runs beside the session instead of taking it.
fn uses_ai(command: &Command) -> bool {
    match command {
        Command::ResolveConflictWithAi { .. } | Command::ResolveAllConflictsWithAi { .. } => true,
        Command::ProposeHeuristicAlignments { options, .. } => options.use_ai,
        _ => false,
    }
}


fn replaces_comparison(command: &Command) -> bool {
    matches!(
        command,
        Command::Open(_)
            | Command::LoadSource { .. }
            | Command::Reload { .. }
            | Command::SetComparisonOptions(_)
            | Command::ApplyAlignments { .. }
            | Command::ApplyHeuristicAlignments { .. }
    )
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


fn analysis_kind(command: &Command) -> Option<AnalysisKind> {
    match command {
        Command::FindFoldRanges { .. } => Some(AnalysisKind::FoldRanges),
        Command::FindSyntaxHighlights { .. } => Some(AnalysisKind::SyntaxHighlights),
        Command::FindScopes { .. } => Some(AnalysisKind::Scopes),
        _ => None,
    }
}


fn job_kind(command: &Command) -> Option<JobKind> {
    match command {
        Command::Open(_) => Some(JobKind::Open),
        Command::LoadSource { .. } | Command::Reload { .. } => Some(JobKind::Reload),
        Command::SetComparisonOptions(_) | Command::ApplyAlignments { .. } | Command::ApplyHeuristicAlignments { .. } => Some(JobKind::Compare),
        Command::ProposeHeuristicAlignments { .. } => Some(JobKind::Heuristics),
        _ => None,
    }
}


/// Runs heavy comparison, reload, or heuristic commands on a worker thread with cancellation and progress.
fn handle_heavy(
    sender: &HostSender,
    registry: &EngineRegistry,
    session: &mut Option<Session>,
    id: RequestId,
    command: Command,
    job: &Job<'_>,
) -> Result<Option<CharDiffWork>, ProtocolError> {
    match command {
        Command::Open(files) => {
            let opened = Session::open_with_job(&files, registry.default_engine(), CharDiffMode::Lazy, job)?;
            log::info!(
                "host: opened A {}, B {}, C {}, output {}",
                files.a.display(),
                files.b.display(),
                describe(files.c.as_deref()),
                describe(files.output.as_deref())
            );
            let work = opened.char_diff_work(registry.default_engine());
            let _ = sender.send(HostMessage::Event(Event::Snapshot(opened.snapshot())));
            *session = Some(opened);
            Ok(work)
        }
        Command::LoadSource { document, path } => {
            let active = active(session)?;
            active.load_source_with_job(document.clone(), &path, registry.default_engine(), CharDiffMode::Lazy, job)?;
            log::info!("host: reloaded {} from {}", document.letter(), path.display());
            let work = active.char_diff_work(registry.default_engine());
            let _ = sender.send(HostMessage::Event(Event::Snapshot(active.snapshot())));
            Ok(work)
        }
        Command::Reload { confirmed } => {
            let active = active(session)?;
            active.reload_with_job(confirmed, registry.default_engine(), CharDiffMode::Lazy, job)?;
            log::info!("host: reloaded all source documents");
            let work = active.char_diff_work(registry.default_engine());
            let _ = sender.send(HostMessage::Event(Event::Snapshot(active.snapshot())));
            Ok(work)
        }
        Command::SetComparisonOptions(options) => {
            let active = active(session)?;
            active.set_comparison_options_with_job(options.clone(), registry.default_engine(), CharDiffMode::Lazy, job)?;
            log::info!("host: comparison options set to {options:?}");
            let work = active.char_diff_work(registry.default_engine());
            let _ = sender.send(HostMessage::Event(Event::Snapshot(active.snapshot())));
            Ok(work)
        }
        Command::ApplyAlignments { confirmed } => {
            let active = active(session)?;
            if active.apply_alignments_with_job(confirmed, registry.default_engine(), CharDiffMode::Lazy, job)? {
                log::info!("host: alignments applied");
                let work = active.char_diff_work(registry.default_engine());
                let _ = sender.send(HostMessage::Event(Event::Snapshot(active.snapshot())));
                return Ok(work);
            }
            Ok(None)
        }
        Command::ProposeHeuristicAlignments { language, options, within, .. } => {
            let proposal = active(session)?.propose_heuristic_alignments_with_job(&language, &options, within, job)?;
            send_proposal(sender, id, proposal);
            Ok(None)
        }
        Command::ApplyHeuristicAlignments { alignments, confirmed, within } => {
            let active = active(session)?;
            if active.apply_heuristic_alignments_with_job(&alignments, within, confirmed, registry.default_engine(), CharDiffMode::Lazy, job)? {
                log::info!("host: {} heuristic alignments applied", alignments.len());
                let work = active.char_diff_work(registry.default_engine());
                let _ = sender.send(HostMessage::Event(Event::Snapshot(active.snapshot())));
                return Ok(work);
            }
            let change = active.alignment_marks_change();
            send_delta(sender, active.revision(), id, change);
            Ok(None)
        }
        other => {
            handle_inline(sender, registry, session, id, other)?;
            Ok(None)
        }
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
        | Command::FindScopes { .. }
        | Command::ApplyHeuristicAlignments { .. }
        | Command::LoadAi { .. }
        | Command::UnloadAi
        | Command::QueryAiStatus
        | Command::ResolveConflictWithAi { .. }
        | Command::ResolveAllConflictsWithAi { .. } => unreachable!("Host: heavy command routed to inline handler"),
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


#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::{Path, PathBuf};

    use kdiff4_protocol::{Client, Document, Labels, Navigation, OpenFiles, in_process};

    use super::*;
    use crate::builtin_engine::BuiltinEngine;
    use crate::parsed::{ParseCache, ParseGate};


    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("kdiff4-core-host-analysis-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }


    fn write(dir: &Path, name: &str, text: &str) -> PathBuf {
        let path = dir.join(name);
        fs::write(&path, text).unwrap();
        path
    }


    fn start_with_session(session: Session) -> (Client, JoinHandle<()>) {
        let (client, endpoint) = in_process();
        let handle = thread::Builder::new()
            .name("kdiff4-host-test".to_string())
            .spawn(move || run_host_loop(endpoint, EngineRegistry::default(), AiService::new(), Some(session)))
            .unwrap();
        (client, handle)
    }


    fn next_message(client: &Client) -> HostMessage {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(message) = client.try_recv().unwrap() {
                if matches!(message, HostMessage::Event(Event::Progress(_))) {
                    continue;
                }
                return message;
            }
            assert!(Instant::now() < deadline, "no message from host");
            thread::sleep(Duration::from_millis(1));
        }
    }


    fn open_rust_session(dir: &Path, a_text: &str, b_text: &str) -> (Session, Arc<ParseCache>, Revision, PathBuf) {
        let a = write(dir, "a.rs", a_text);
        let b = write(dir, "b.rs", b_text);
        let session = Session::open(
            &OpenFiles {
                a: a.clone(),
                b,
                c: None,
                output: Some(dir.join("out.rs")),
                labels: Labels::default(),
                allow_missing: Vec::new(),
            },
            &BuiltinEngine,
        )
        .unwrap();
        let cache = session.parse_cache();
        let revision = session.revision();
        (session, cache, revision, a)
    }


    #[test]
    fn inline_commands_are_not_blocked_by_running_analysis() {
        let dir = temp_dir("nonblocking");
        let (session, cache, revision, _) = open_rust_session(
            &dir,
            "fn a() {\n    let x = 1;\n}\n",
            "fn a() {\n    let x = 2;\n}\n",
        );
        let gate = ParseGate::new();
        cache.set_gate(Some(gate.clone()));
        let (mut client, host) = start_with_session(session);

        let analysis_id = client
            .send(Command::FindSyntaxHighlights {
                language: "Rust".to_string(),
                documents: vec![Document::A],
            })
            .unwrap();
        gate.wait_entered();

        let nav_id = client
            .send(Command::Navigate {
                base: revision,
                from: None,
                to: Navigation::NextDifference,
                include_alignments: false,
            })
            .unwrap();

        let mut saw_nav_response = false;
        while !saw_nav_response {
            match next_message(&client) {
                HostMessage::Event(Event::SyntaxHighlights(_)) => panic!("analysis finished before inline command"),
                HostMessage::Event(Event::CurrentRegion(_)) => {}
                HostMessage::Response(response) => {
                    assert_eq!(response.id, nav_id);
                    assert_eq!(response.result, Ok(()));
                    saw_nav_response = true;
                }
                other => panic!("unexpected message while analysis blocked: {other:?}"),
            }
        }

        cache.set_gate(None);
        gate.release();

        match next_message(&client) {
            HostMessage::Event(Event::SyntaxHighlights(found)) => assert_eq!(found.cause, Some(analysis_id.clone())),
            other => panic!("expected syntax highlights, got {other:?}"),
        }
        match next_message(&client) {
            HostMessage::Response(response) => {
                assert_eq!(response.id, analysis_id);
                assert_eq!(response.result, Ok(()));
            }
            other => panic!("expected analysis response, got {other:?}"),
        }

        drop(client);
        host.join().unwrap();
        let _ = fs::remove_dir_all(&dir);
    }


    #[test]
    fn syntax_highlights_and_fold_ranges_share_cached_parse_tree() {
        let dir = temp_dir("cache-hit");
        let (session, cache, _, _) = open_rust_session(
            &dir,
            "fn a() {\n    let x = 1;\n}\n",
            "fn b() {\n    let y = 2;\n}\n",
        );
        let (mut client, host) = start_with_session(session);

        let highlights_id = client
            .send(Command::FindSyntaxHighlights {
                language: "Rust".to_string(),
                documents: vec![Document::A, Document::B],
            })
            .unwrap();
        match next_message(&client) {
            HostMessage::Event(Event::SyntaxHighlights(found)) => assert_eq!(found.cause, Some(highlights_id.clone())),
            other => panic!("expected syntax highlights, got {other:?}"),
        }
        match next_message(&client) {
            HostMessage::Response(response) => {
                assert_eq!(response.id, highlights_id);
                assert_eq!(response.result, Ok(()));
            }
            other => panic!("expected highlights response, got {other:?}"),
        }
        assert_eq!(cache.parse_count(), 2);

        let folds_id = client
            .send(Command::FindFoldRanges {
                language: "Rust".to_string(),
                documents: vec![Document::A, Document::B],
            })
            .unwrap();
        match next_message(&client) {
            HostMessage::Event(Event::FoldRanges(found)) => {
                assert_eq!(found.cause, Some(folds_id.clone()));
                assert_eq!(found.documents.len(), 2);
                assert_eq!(found.documents[0].1, vec![0..3]);
                assert_eq!(found.documents[1].1, vec![0..3]);
            }
            other => panic!("expected fold ranges, got {other:?}"),
        }
        match next_message(&client) {
            HostMessage::Response(response) => {
                assert_eq!(response.id, folds_id);
                assert_eq!(response.result, Ok(()));
            }
            other => panic!("expected fold response, got {other:?}"),
        }
        assert_eq!(cache.parse_count(), 2);

        let scopes_id = client
            .send(Command::FindScopes {
                language: "Rust".to_string(),
                documents: vec![Document::A, Document::B],
            })
            .unwrap();
        match next_message(&client) {
            HostMessage::Event(Event::Scopes(found)) => {
                assert_eq!(found.cause, Some(scopes_id.clone()));
                assert_eq!(found.documents.len(), 2);
                assert_eq!(found.documents[0].1, vec![0..3]);
                assert_eq!(found.documents[1].1, vec![0..3]);
            }
            other => panic!("expected scopes, got {other:?}"),
        }
        match next_message(&client) {
            HostMessage::Response(response) => {
                assert_eq!(response.id, scopes_id);
                assert_eq!(response.result, Ok(()));
            }
            other => panic!("expected scopes response, got {other:?}"),
        }
        assert_eq!(cache.parse_count(), 2);

        drop(client);
        host.join().unwrap();
        let _ = fs::remove_dir_all(&dir);
    }


    #[test]
    fn cancel_stops_running_and_queued_analysis_without_stale_results() {
        let dir = temp_dir("cancel");
        let (session, cache, _, _) = open_rust_session(
            &dir,
            "fn a() {\n    let x = 1;\n}\n",
            "fn b() {\n    let y = 2;\n}\n",
        );
        let gate = ParseGate::new();
        cache.set_gate(Some(gate.clone()));
        let (mut client, host) = start_with_session(session);

        let first_id = client
            .send(Command::FindSyntaxHighlights {
                language: "Rust".to_string(),
                documents: vec![Document::A],
            })
            .unwrap();
        let second_id = client
            .send(Command::FindFoldRanges {
                language: "Rust".to_string(),
                documents: vec![Document::B],
            })
            .unwrap();
        gate.wait_entered();

        let cancel_id = client.send(Command::Cancel).unwrap();
        thread::sleep(Duration::from_millis(20));
        cache.set_gate(None);
        gate.release();

        let mut canceled = Vec::new();
        let mut saw_cancel = false;
        while !saw_cancel || canceled.len() < 2 {
            match next_message(&client) {
                HostMessage::Event(Event::SyntaxHighlights(_)) | HostMessage::Event(Event::FoldRanges(_)) => {
                    panic!("stale analysis event emitted after cancel");
                }
                HostMessage::Response(response) if response.id == cancel_id => {
                    assert_eq!(response.result, Ok(()));
                    saw_cancel = true;
                }
                HostMessage::Response(response) => {
                    assert_eq!(response.result.unwrap_err().kind, ErrorKind::Canceled);
                    canceled.push(response.id);
                }
                other => panic!("unexpected message: {other:?}"),
            }
        }
        assert!(canceled.contains(&first_id));
        assert!(canceled.contains(&second_id));

        drop(client);
        host.join().unwrap();
        let _ = fs::remove_dir_all(&dir);
    }


    #[test]
    fn reload_cancels_running_and_queued_analysis_and_clears_cache() {
        let dir = temp_dir("reload-cancel");
        let (session, cache, _, a_path) = open_rust_session(
            &dir,
            "fn a() {\n    let x = 1;\n}\n",
            "fn b() {\n    let y = 2;\n}\n",
        );
        let gate = ParseGate::new();
        cache.set_gate(Some(gate.clone()));
        let (mut client, host) = start_with_session(session);

        let first_id = client
            .send(Command::FindSyntaxHighlights {
                language: "Rust".to_string(),
                documents: vec![Document::A],
            })
            .unwrap();
        let second_id = client
            .send(Command::FindFoldRanges {
                language: "Rust".to_string(),
                documents: vec![Document::B],
            })
            .unwrap();
        gate.wait_entered();

        fs::write(&a_path, "fn a_reloaded() {\n    let x = 42;\n}\n").unwrap();
        let reload_id = client.send(Command::Reload { confirmed: true }).unwrap();
        thread::sleep(Duration::from_millis(20));
        cache.set_gate(None);
        gate.release();

        let mut canceled = Vec::new();
        let mut saw_snapshot = false;
        let mut saw_reload = false;
        while !saw_reload || canceled.len() < 2 {
            match next_message(&client) {
                HostMessage::Event(Event::SyntaxHighlights(_)) | HostMessage::Event(Event::FoldRanges(_)) => {
                    panic!("stale analysis event emitted across reload");
                }
                HostMessage::Event(Event::Snapshot(_)) => saw_snapshot = true,
                HostMessage::Response(response) if response.id == reload_id => {
                    assert_eq!(response.result, Ok(()));
                    saw_reload = true;
                }
                HostMessage::Response(response) => {
                    assert_eq!(response.result.unwrap_err().kind, ErrorKind::Canceled);
                    canceled.push(response.id);
                }
                other => panic!("unexpected message: {other:?}"),
            }
        }
        assert!(saw_snapshot);
        assert!(canceled.contains(&first_id));
        assert!(canceled.contains(&second_id));
        let parses_before = cache.parse_count();

        let folds_id = client
            .send(Command::FindFoldRanges {
                language: "Rust".to_string(),
                documents: vec![Document::A],
            })
            .unwrap();
        match next_message(&client) {
            HostMessage::Event(Event::FoldRanges(found)) => {
                assert_eq!(found.cause, Some(folds_id.clone()));
                assert_eq!(found.documents[0].1, vec![0..3]);
            }
            other => panic!("expected fold ranges after reload, got {other:?}"),
        }
        match next_message(&client) {
            HostMessage::Response(response) => {
                assert_eq!(response.id, folds_id);
                assert_eq!(response.result, Ok(()));
            }
            other => panic!("expected fold response, got {other:?}"),
        }
        assert_eq!(cache.parse_count(), parses_before + 1);

        drop(client);
        host.join().unwrap();
        let _ = fs::remove_dir_all(&dir);
    }


    #[test]
    fn parallel_analysis_preserves_document_order_and_reuses_cache() {
        let dir = temp_dir("parallel");
        const COUNT: usize = 650;
        let mut big_a = String::new();
        let mut big_b = String::new();
        for i in 0..COUNT {
            big_a.push_str(&format!("fn fa_{i}() {{\n    let x = {i};\n}}\n"));
            big_b.push_str(&format!("fn fb_{i}() {{\n    let y = {i};\n}}\n"));
        }
        assert!(big_a.len() + big_b.len() >= 32 * 1024);
        let (session, cache, _, _) = open_rust_session(&dir, &big_a, &big_b);
        let (mut client, host) = start_with_session(session);

        let folds_id = client
            .send(Command::FindFoldRanges {
                language: "Rust".to_string(),
                documents: vec![Document::B, Document::A],
            })
            .unwrap();
        match next_message(&client) {
            HostMessage::Event(Event::FoldRanges(found)) => {
                assert_eq!(found.cause, Some(folds_id.clone()));
                assert_eq!(found.documents.len(), 2);
                assert_eq!(found.documents[0].0, Document::B);
                assert_eq!(found.documents[1].0, Document::A);
                assert_eq!(found.documents[0].1.len(), COUNT);
                assert_eq!(found.documents[1].1.len(), COUNT);
            }
            other => panic!("expected fold ranges, got {other:?}"),
        }
        match next_message(&client) {
            HostMessage::Response(response) => assert_eq!(response.result, Ok(())),
            other => panic!("expected fold response, got {other:?}"),
        }
        assert_eq!(cache.parse_count(), 2);

        let highlights_id = client
            .send(Command::FindSyntaxHighlights {
                language: "Rust".to_string(),
                documents: vec![Document::B, Document::A],
            })
            .unwrap();
        match next_message(&client) {
            HostMessage::Event(Event::SyntaxHighlights(found)) => {
                assert_eq!(found.cause, Some(highlights_id.clone()));
                assert_eq!(found.documents[0].0, Document::B);
                assert_eq!(found.documents[1].0, Document::A);
                assert_eq!(found.documents[0].1.lines.len(), COUNT * 3);
                assert_eq!(found.documents[1].1.lines.len(), COUNT * 3);
            }
            other => panic!("expected syntax highlights, got {other:?}"),
        }
        match next_message(&client) {
            HostMessage::Response(response) => assert_eq!(response.result, Ok(())),
            other => panic!("expected highlights response, got {other:?}"),
        }
        assert_eq!(cache.parse_count(), 2);

        drop(client);
        host.join().unwrap();
        let _ = fs::remove_dir_all(&dir);
    }
}
