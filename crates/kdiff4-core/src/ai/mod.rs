pub mod align;
mod chat;
mod error;
pub mod resolve;
mod runtime;

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::thread;
use std::time::Duration;

use kdiff4_protocol::{AiModel, AiState, AiStatus, Event, HostMessage, HostSender};
use serde_json::Value;

pub use self::error::AiError;
use self::runtime::{ManagedServer, ai_root_dir, ensure_model, ensure_runtime, validate_loopback_url};

const ENDPOINT_OVERRIDE_ENV: &str = "KDIFF4_AI_ENDPOINT";
const WAIT_POLL_INTERVAL: Duration = Duration::from_millis(50);


struct RuntimeInner {
    status: AiStatus,
    server: Option<ManagedServer>,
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
            let mut inner = self.0.inner.lock().unwrap_or_else(PoisonError::into_inner);
            inner.subscribers.push(sender.clone());
            inner.status.clone()
        };
        if status != AiStatus::default() {
            let _ = sender.send(HostMessage::Event(Event::AiStatus(status)));
        }
    }

    pub fn status(&self) -> AiStatus {
        self.0.inner.lock().unwrap_or_else(PoisonError::into_inner).status.clone()
    }

    /// Starts loading `model` into VRAM on a background thread. Returns immediately.
    pub fn start_load(&self, model: AiModel) {
        let (generation, cancel, mock_endpoint, ai_dir) = {
            let mut inner = self.0.inner.lock().unwrap_or_else(PoisonError::into_inner);
            if matches!(&inner.status.state, AiState::Loaded { model: active } if *active == model) {
                let alive = inner.mock_endpoint.is_some() || inner.server.as_mut().is_some_and(ManagedServer::is_alive);
                if alive {
                    return;
                }
            }
            if matches!(&inner.status.state, AiState::Loading { model: active, .. } if *active == model) {
                return;
            }
            if let Some(previous) = inner.load_cancel.take() {
                previous.store(true, Ordering::Release);
            }
            inner.server.take();
            inner.load_generation += 1;
            let generation = inner.load_generation;
            let cancel = Arc::new(AtomicBool::new(false));
            inner.load_cancel = Some(cancel.clone());
            inner.status = AiStatus {
                state: AiState::Loading {
                    model: model.clone(),
                    phase: "Preparing local AI…".to_string(),
                    done: 0,
                    total: 0,
                },
                error: None,
            };
            broadcast_locked(&mut inner);
            (generation, cancel, inner.mock_endpoint.clone(), inner.ai_dir.clone())
        };
        let service = self.clone();
        let spawned = thread::Builder::new().name("kdiff4-ai-load".to_string()).spawn(move || {
            if let Some(endpoint) = mock_endpoint {
                let mut inner = service.0.inner.lock().unwrap_or_else(PoisonError::into_inner);
                if inner.load_generation == generation && !cancel.load(Ordering::Acquire) {
                    inner.load_cancel = None;
                    inner.status = AiStatus {
                        state: AiState::Loaded { model },
                        error: None,
                    };
                    log::info!("ai: ready using loopback endpoint {endpoint}");
                    broadcast_locked(&mut inner);
                    service.0.ready_cv.notify_all();
                }
                return;
            }
            let report = |phase: String, done: u64, total: u64| {
                let mut inner = service.0.inner.lock().unwrap_or_else(PoisonError::into_inner);
                if inner.load_generation != generation || cancel.load(Ordering::Acquire) {
                    return;
                }
                inner.status = AiStatus {
                    state: AiState::Loading { model: model.clone(), phase, done, total },
                    error: None,
                };
                broadcast_locked(&mut inner);
            };
            let result = (|| -> Result<ManagedServer, AiError> {
                let server_exe = ensure_runtime(&ai_dir, &cancel, report)?;
                let model_file = ensure_model(&ai_dir, model.clone(), &cancel, report)?;
                report(format!("Loading {} into VRAM…", model.short_label()), 0, 0);
                ManagedServer::start(&server_exe, &model_file, &cancel)
            })();
            let mut inner = service.0.inner.lock().unwrap_or_else(PoisonError::into_inner);
            if inner.load_generation != generation {
                return;
            }
            inner.load_cancel = None;
            match result {
                Ok(server) if !cancel.load(Ordering::Acquire) => {
                    log::info!("ai: loaded {} at {}", model.display_name(), server.endpoint());
                    inner.server = Some(server);
                    inner.status = AiStatus {
                        state: AiState::Loaded { model },
                        error: None,
                    };
                }
                Ok(_) => {
                    inner.status = AiStatus { state: AiState::Unloaded, error: None };
                }
                Err(error) if error == AiError::Canceled || cancel.load(Ordering::Acquire) => {
                    inner.status = AiStatus { state: AiState::Unloaded, error: None };
                }
                Err(error) => {
                    log::error!("ai: failed to load {}: {error}", model.display_name());
                    inner.status = AiStatus { state: AiState::Unloaded, error: Some(error.to_string()) };
                }
            }
            broadcast_locked(&mut inner);
            service.0.ready_cv.notify_all();
        });
        if let Err(error) = spawned {
            let mut inner = self.0.inner.lock().unwrap_or_else(PoisonError::into_inner);
            if inner.load_generation == generation {
                inner.load_cancel = None;
                inner.status = AiStatus {
                    state: AiState::Unloaded,
                    error: Some(format!("cannot start AI loader thread: {error}")),
                };
                broadcast_locked(&mut inner);
                self.0.ready_cv.notify_all();
            }
        }
    }

    /// Cancels any active load and stops the managed local server to free VRAM.
    pub fn unload(&self) {
        let mut inner = self.0.inner.lock().unwrap_or_else(PoisonError::into_inner);
        inner.load_generation += 1;
        if let Some(cancel) = inner.load_cancel.take() {
            cancel.store(true, Ordering::Release);
        }
        inner.server.take();
        inner.status = AiStatus { state: AiState::Unloaded, error: None };
        broadcast_locked(&mut inner);
        self.0.ready_cv.notify_all();
    }

    pub fn shutdown(&self) {
        self.unload();
    }

    /// Ensures `model` is loaded on localhost and returns its base URL. Automatically starts loading if unloaded.
    pub fn ensure_loaded(&self, model: AiModel, cancel: &AtomicBool) -> Result<String, AiError> {
        if cancel.load(Ordering::Acquire) {
            return Err(AiError::Canceled);
        }
        self.start_load(model.clone());
        let mut inner = self.0.inner.lock().unwrap_or_else(PoisonError::into_inner);
        loop {
            if cancel.load(Ordering::Acquire) {
                return Err(AiError::Canceled);
            }
            match &inner.status.state {
                AiState::Loaded { model: active } if *active == model => {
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
        user: &str,
        schema_name: &str,
        schema: Value,
        cancel: &AtomicBool,
    ) -> Result<String, AiError> {
        let base = validate_loopback_url(endpoint)?;
        if cancel.load(Ordering::Acquire) {
            return Err(AiError::Canceled);
        }
        chat::ask(format!("{base}/v1/chat/completions"), chat::request_body(system, user, schema_name, schema), cancel)
    }
}


fn broadcast_locked(inner: &mut RuntimeInner) {
    let message = HostMessage::Event(Event::AiStatus(inner.status.clone()));
    inner.subscribers.retain(|sender| sender.send(message.clone()).is_ok());
}
