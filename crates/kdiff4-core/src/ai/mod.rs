pub mod align;
mod chat;
mod download;
mod draft;
mod error;
mod examples;
pub mod resolve;
mod runtime;
mod server;
mod sha256;
#[cfg(test)]
mod test_dir;

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError, Weak};
use std::thread;
use std::time::{Duration, Instant};

use kdiff4_protocol::{AiModel, AiState, AiStatus, Event, HostMessage, HostSender};
use serde_json::Value;

pub use self::error::AiError;
use self::runtime::{ai_root_dir, check_installed, ensure_model, ensure_runtime, models_dir, server_records_dir, validate_loopback_url};
use self::server::{ManagedServer, stop_abandoned_servers};

const ENDPOINT_OVERRIDE_ENV: &str = "KDIFF4_AI_ENDPOINT";
const WAIT_POLL_INTERVAL: Duration = Duration::from_millis(50);
const WATCH_INTERVAL: Duration = if cfg!(test) { Duration::from_millis(20) } else { Duration::from_secs(1) };
/// How long the program waits at exit for a server that is just starting to be stopped.
const SHUTDOWN_GRACE: Duration = Duration::from_secs(3);


struct RuntimeInner {
    status: AiStatus,
    server: Option<ManagedServer>,
    /// A loader is starting a server that isn't in `server` yet, though it may already take up VRAM.
    starting: bool,
    load_cancel: Option<Arc<AtomicBool>>,
    load_generation: u64,
    subscribers: Vec<HostSender>,
    mock_endpoint: Option<String>,
    ai_dir: PathBuf,
}


struct AiRuntime {
    inner: Mutex<RuntimeInner>,
    ready_cv: Condvar,
}


impl AiRuntime {
    fn lock(&self) -> MutexGuard<'_, RuntimeInner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }
}


impl RuntimeInner {
    /// Whether `model` is loaded and works, or is being loaded.
    fn is_active(&mut self, model: AiModel) -> bool {
        match &self.status.state {
            AiState::Loaded { model: active, .. } if *active == model => self.mock_endpoint.is_some() || self.server.as_mut().is_some_and(ManagedServer::is_alive),
            AiState::Loading { model: active, .. } => *active == model,
            _ => false,
        }
    }

    fn set_status(&mut self, state: AiState, error: Option<String>) {
        self.status = AiStatus { state, error };
        let message = HostMessage::Event(Event::AiStatus(self.status.clone()));
        self.subscribers.retain(|sender| sender.send(message.clone()).is_ok());
    }
}


/// Shared local AI service owned once per application window and passed to every tab's engine host so only one model copy is loaded in VRAM.
#[derive(Clone)]
pub struct AiService(Arc<AiRuntime>);


impl Default for AiService {
    fn default() -> Self {
        Self::new()
    }
}


impl AiService {
    pub fn new() -> Self {
        let mock_endpoint = std::env::var(ENDPOINT_OVERRIDE_ENV)
            .ok()
            .filter(|value| !value.trim().is_empty())
            .and_then(|value| match validate_loopback_url(&value) {
                Ok(url) => Some(url),
                Err(error) => {
                    log::warn!("ai: ignoring {ENDPOINT_OVERRIDE_ENV}: {error}");
                    None
                }
            });
        Self::create(ai_root_dir(), mock_endpoint)
    }

    pub fn with_mock_endpoint(url: String) -> Result<Self, AiError> {
        let validated = validate_loopback_url(&url)?;
        Ok(Self::create(ai_root_dir(), Some(validated)))
    }

    fn create(ai_dir: PathBuf, mock_endpoint: Option<String>) -> Self {
        AiService(Arc::new(AiRuntime {
            inner: Mutex::new(RuntimeInner {
                status: AiStatus::default(),
                server: None,
                starting: false,
                load_cancel: None,
                load_generation: 0,
                subscribers: Vec::new(),
                mock_endpoint,
                ai_dir,
            }),
            ready_cv: Condvar::new(),
        }))
    }

    pub fn subscribe(&self, sender: HostSender) {
        let status = {
            let mut inner = self.0.lock();
            inner.subscribers.push(sender.clone());
            inner.status.clone()
        };
        if status != AiStatus::default() {
            let _ = sender.send(HostMessage::Event(Event::AiStatus(status)));
        }
    }

    pub fn status(&self) -> AiStatus {
        self.0.lock().status.clone()
    }

    /// Starts loading `model` on a background thread and returns at once. Missing files are downloaded only if `download` is `true`; otherwise they are an `AiError::DownloadNeeded` and nothing changes.
    pub fn start_load(&self, model: AiModel, download: bool) -> Result<(), AiError> {
        let mut inner = self.0.lock();
        if inner.is_active(model) {
            return Ok(());
        }
        if inner.mock_endpoint.is_none() && !download {
            check_installed(&inner.ai_dir, model)?;
        }
        if let Some(previous) = inner.load_cancel.take() {
            previous.store(true, Ordering::Release);
        }
        inner.server.take();
        inner.load_generation += 1;
        if inner.mock_endpoint.is_some() {
            inner.set_status(AiState::Loaded { model, device: None }, None);
            self.0.ready_cv.notify_all();
            return Ok(());
        }
        let load = Load { model, generation: inner.load_generation, cancel: Arc::new(AtomicBool::new(false)), ai_dir: inner.ai_dir.clone() };
        inner.load_cancel = Some(load.cancel.clone());
        inner.set_status(AiState::Loading { model, phase: "Preparing local AI…".to_string(), done: 0, total: 0 }, None);
        let runtime = self.0.clone();
        let spawned = thread::Builder::new().name("kdiff4-ai-load".to_string()).spawn(move || {
            let generation = load.generation;
            let watched = Arc::downgrade(&runtime);
            let loaded = load.run(&runtime);
            drop(runtime);
            if loaded {
                watch_server(&watched, generation);
            }
        });
        if let Err(error) = spawned {
            inner.load_cancel = None;
            inner.set_status(AiState::Unloaded, None);
            self.0.ready_cv.notify_all();
            return Err(AiError::Unavailable(format!("cannot start AI loader thread: {error}")));
        }
        Ok(())
    }

    /// Cancels any active load and stops the managed local server to free VRAM.
    pub fn unload(&self) {
        let mut inner = self.0.lock();
        inner.load_generation += 1;
        if let Some(cancel) = inner.load_cancel.take() {
            cancel.store(true, Ordering::Release);
        }
        inner.server.take();
        inner.set_status(AiState::Unloaded, None);
        self.0.ready_cv.notify_all();
    }

    /// Unloads the model and waits until no server is left, for the end of the program.
    pub fn shutdown(&self) {
        self.unload();
        let deadline = Instant::now() + SHUTDOWN_GRACE;
        let mut inner = self.0.lock();
        while inner.starting && Instant::now() < deadline {
            inner = self.0.ready_cv.wait_timeout(inner, WAIT_POLL_INTERVAL).unwrap_or_else(PoisonError::into_inner).0;
        }
    }

    /// Ensures `model` is loaded on localhost and returns its base URL. Starts loading it if it is not loaded, but never downloads anything.
    pub fn ensure_loaded(&self, model: AiModel, cancel: &AtomicBool) -> Result<String, AiError> {
        if cancel.load(Ordering::Acquire) {
            return Err(AiError::Canceled);
        }
        self.start_load(model, false)?;
        let mut inner = self.0.lock();
        loop {
            if cancel.load(Ordering::Acquire) {
                return Err(AiError::Canceled);
            }
            match &inner.status.state {
                AiState::Loaded { model: active, .. } if *active == model => {
                    if let Some(endpoint) = inner.mock_endpoint.clone() {
                        return Ok(endpoint);
                    }
                    if let Some(server) = inner.server.as_mut()
                        && server.is_alive()
                    {
                        return Ok(server.endpoint());
                    }
                    return Err(AiError::Unavailable("local AI server stopped unexpectedly".to_string()));
                }
                AiState::Loading { model: active, .. } if *active == model => {
                    let (guard, _) = self.0.ready_cv.wait_timeout(inner, WAIT_POLL_INTERVAL).unwrap_or_else(PoisonError::into_inner);
                    inner = guard;
                }
                AiState::Unloaded => {
                    return Err(AiError::Unavailable(inner.status.error.clone().unwrap_or_else(|| "local AI model was unloaded".to_string())));
                }
                _ => {
                    return Err(AiError::Unavailable("local AI model changed while waiting to load".to_string()));
                }
            }
        }
    }

    /// Calls `{endpoint}/v1/chat/completions` on loopback with strict JSON schema output, supporting SSE streaming and cancellation.
    pub fn chat_json(
        &self,
        endpoint: &str,
        system: &str,
        turns: &[&str],
        schema_name: &str,
        schema: Value,
        cancel: &AtomicBool,
    ) -> Result<String, AiError> {
        let base = validate_loopback_url(endpoint)?;
        if cancel.load(Ordering::Acquire) {
            return Err(AiError::Canceled);
        }
        chat::ask(format!("{base}/v1/chat/completions"), chat::request_body(system, turns, schema_name, schema), cancel)
    }
}


/// One attempt to load a model, made on its own thread.
struct Load {
    model: AiModel,
    generation: u64,
    cancel: Arc<AtomicBool>,
    ai_dir: PathBuf,
}


impl Load {
    /// Loads the model and publishes the outcome, unless something else was started meanwhile. Returns whether the model is loaded.
    fn run(&self, runtime: &AiRuntime) -> bool {
        let report = |phase: String, done: u64, total: u64| {
            let mut inner = runtime.lock();
            if inner.load_generation == self.generation {
                inner.set_status(AiState::Loading { model: self.model, phase, done, total }, None);
            }
        };
        let files = ensure_runtime(&self.ai_dir, &self.cancel, &report).and_then(|server_exe| Ok((server_exe, ensure_model(&self.ai_dir, self.model, &self.cancel, &report)?)));
        let started = files.and_then(|(server_exe, model_file)| {
            self.wait_for_previous_start(runtime)?;
            report(format!("Loading {}…", self.model.short_label()), 0, 0);
            Ok(self.start_server(&server_exe, &model_file))
        });
        let mut inner = runtime.lock();
        let result = match started {
            Ok(result) => {
                inner.starting = false;
                result
            }
            Err(error) => Err(error),
        };
        runtime.ready_cv.notify_all();
        if inner.load_generation != self.generation {
            drop(result);
            return false;
        }
        inner.load_cancel = None;
        match result {
            Ok(server) => {
                let device = server.device();
                log::info!("ai: loaded {} at {} ({device:?})", self.model.display_name(), server.endpoint());
                inner.server = Some(server);
                inner.set_status(AiState::Loaded { model: self.model, device }, None);
                true
            }
            Err(error) => {
                log::error!("ai: failed to load {}: {error}", self.model.display_name());
                inner.set_status(AiState::Unloaded, Some(error.to_string()));
                false
            }
        }
    }

    /// Waits until a canceled load has stopped its server, so that two models never compete for VRAM, and marks this one as starting.
    fn wait_for_previous_start(&self, runtime: &AiRuntime) -> Result<(), AiError> {
        let mut inner = runtime.lock();
        while inner.starting && !self.cancel.load(Ordering::Acquire) {
            inner = runtime.ready_cv.wait_timeout(inner, WAIT_POLL_INTERVAL).unwrap_or_else(PoisonError::into_inner).0;
        }
        if self.cancel.load(Ordering::Acquire) {
            return Err(AiError::Canceled);
        }
        inner.starting = true;
        Ok(())
    }

    fn start_server(&self, server_exe: &Path, model_file: &Path) -> Result<ManagedServer, AiError> {
        let records_dir = server_records_dir(&self.ai_dir);
        stop_abandoned_servers(&records_dir, &models_dir(&self.ai_dir));
        ManagedServer::start(server_exe, model_file, &records_dir, &self.cancel)
    }
}


/// Reports it when the server of load `generation` ends by itself. Returns once that load is no longer the current one.
fn watch_server(runtime: &Weak<AiRuntime>, generation: u64) {
    loop {
        thread::sleep(WATCH_INTERVAL);
        let Some(runtime) = runtime.upgrade() else { return };
        let mut inner = runtime.lock();
        if inner.load_generation != generation {
            return;
        }
        if inner.server.as_mut().is_some_and(ManagedServer::is_alive) {
            continue;
        }
        let log = inner.server.take().map(|server| server.recent_log()).unwrap_or_default();
        log::error!("ai: llama-server stopped unexpectedly: {log}");
        inner.load_generation += 1;
        inner.set_status(AiState::Unloaded, Some("the local AI server stopped unexpectedly".to_string()));
        runtime.ready_cv.notify_all();
        return;
    }
}


#[cfg(test)]
mod tests {
    use kdiff4_protocol::in_process;

    use super::server::background_command;
    use super::test_dir::TestDir;
    use super::*;

    fn next_status(client: &kdiff4_protocol::Client) -> AiStatus {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            match client.try_recv().expect("Test: channel open") {
                Some(HostMessage::Event(Event::AiStatus(status))) => return status,
                Some(other) => panic!("Test: unexpected {other:?}"),
                None => {
                    assert!(Instant::now() < deadline, "Test: no status arrived");
                    thread::sleep(Duration::from_millis(5));
                }
            }
        }
    }

    #[test]
    fn a_missing_model_is_reported_and_not_downloaded() {
        let dir = TestDir::new("service-missing");
        let ai = AiService::create(dir.path().to_path_buf(), None);
        for result in [ai.start_load(AiModel::Qwen7B, false), ai.ensure_loaded(AiModel::Qwen7B, &AtomicBool::new(false)).map(|_| ())] {
            let error = result.expect_err("Test: nothing is installed");
            assert!(matches!(error, AiError::DownloadNeeded(_) | AiError::Unavailable(_)), "{error}");
        }
        assert_eq!(ai.status(), AiStatus::default());
        assert_eq!(std::fs::read_dir(dir.path()).expect("Test: list").count(), 0);
    }

    #[test]
    fn a_server_that_ends_by_itself_turns_the_model_off() {
        let dir = TestDir::new("service-death");
        let ai = AiService::create(dir.path().to_path_buf(), None);
        let (client, endpoint) = in_process();
        let child = background_command(std::env::current_exe().expect("Test: own path")).arg("--list").stdout(std::process::Stdio::null()).spawn().expect("Test: short-lived process");
        ai.subscribe(endpoint.sender());
        {
            let mut inner = ai.0.lock();
            inner.load_generation = 7;
            inner.server = Some(ManagedServer::from_child(child));
            inner.set_status(AiState::Loaded { model: AiModel::Qwen7B, device: None }, None);
        }
        assert!(matches!(next_status(&client).state, AiState::Loaded { .. }));
        watch_server(&Arc::downgrade(&ai.0), 7);
        let status = next_status(&client);
        assert_eq!(status.state, AiState::Unloaded);
        assert!(status.error.is_some_and(|error| error.contains("stopped unexpectedly")));
    }

    #[test]
    fn a_failed_start_is_reported_and_leaves_the_next_one_free_to_start() {
        let dir = TestDir::new("service-start");
        let ai = AiService::create(dir.path().to_path_buf(), None);
        let load = Load { model: AiModel::Qwen7B, generation: 0, cancel: Arc::new(AtomicBool::new(false)), ai_dir: dir.path().to_path_buf() };
        load.wait_for_previous_start(&ai.0).expect("Test: nothing else is starting");
        assert!(ai.0.lock().starting);
        let second = Load { model: AiModel::Qwen14B, generation: 0, cancel: Arc::new(AtomicBool::new(false)), ai_dir: dir.path().to_path_buf() };
        thread::scope(|scope| {
            let waiting = scope.spawn(|| second.wait_for_previous_start(&ai.0));
            thread::sleep(Duration::from_millis(100));
            assert!(!waiting.is_finished());
            ai.0.lock().starting = false;
            assert_eq!(waiting.join().expect("Test: joined"), Ok(()));
        });
        assert!(load.start_server(&dir.path().join("missing"), &dir.path().join("missing.gguf")).is_err());
    }
}
