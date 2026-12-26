use std::collections::hash_map::RandomState;
use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::fs::{self, File, TryLockError};
use std::hash::BuildHasher;
use std::io::{self, BufRead, BufReader, ErrorKind, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{self, Child, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::Context;
use kdiff4_gui::{
    HandoffDocument, HandoffState, LaunchEvent, OpenCompletion, OpenDocument, OpenRequest, RestartRequest, RestoredCompletion, RestoredTab,
};
use kdiff4_protocol::{Document, Labels, OpenFiles};
use serde::{Deserialize, Serialize};

use crate::interrupt;

pub const SERVER_ENV: &str = "KDIFF4_WINDOW_DIRECTORY";
pub const RESTORE_TABS_ENV: &str = "KDIFF4_RESTORE_TABS";
const STARTUP_WAIT_INTERVAL: Duration = Duration::from_millis(10);
const START_TIMEOUT: Duration = Duration::from_secs(15);
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(2);
const DROP_FLUSH_TIMEOUT: Duration = Duration::from_millis(25);
const ACCEPT_RETRY_INTERVAL: Duration = Duration::from_millis(20);
/// Accept failures in a row after which the window stops listening for launches.
const MAX_ACCEPT_FAILURES: usize = 50;
const LIVE: &str = "live";
const LIVE_HANDOFF: &str = "live-handoff";
const HANDOFF: &str = "handoff.json";
const STARTUP: &str = "startup.json";
const ENDPOINT: &str = "endpoint";
#[cfg(unix)]
const SOCKET_NAME: &str = "ipc.sock";
const CALLER_PREFIX: &str = "caller-";

pub type Waker = Arc<OnceLock<Box<dyn Fn() + Send + Sync>>>;


#[derive(Debug, Serialize, Deserialize)]
struct Invocation {
    document: LaunchFiles,
    /// True when the launcher exits as soon as the window accepts the request, instead of waiting for a tab to close.
    #[serde(default)]
    dispatched: bool,
}


#[derive(Debug, Serialize, Deserialize)]
struct StartupInvocation {
    request_id: String,
    invocation: Invocation,
}


#[derive(Debug, Serialize, Deserialize)]
enum WireRequest {
    Submit {
        request_id: String,
        invocation: Invocation,
    },
    Attach {
        request_id: String,
    },
    Shutdown,
}


#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
enum WireResponse {
    Result(bool),
    Handoff,
    Retry,
    Lost,
}


#[derive(Debug, Clone, PartialEq, Eq)]
enum EndpointKind {
    #[cfg(unix)]
    Unix(PathBuf),
    Tcp {
        port: u16,
        token: String,
    },
}


#[derive(Debug, Clone, PartialEq, Eq)]
struct EndpointInfo {
    generation: String,
    kind: EndpointKind,
}


impl EndpointInfo {
    fn encode(&self) -> String {
        match &self.kind {
            #[cfg(unix)]
            EndpointKind::Unix(_) => format!("unix:{}\n", self.generation),
            EndpointKind::Tcp { port, token } => format!("tcp:{}:{port}:{token}\n", self.generation),
        }
    }

    fn decode(window: &Path, text: &str) -> io::Result<Self> {
        let line = text.trim();
        let mut parts = line.split(':');
        let scheme = parts.next().ok_or_else(|| io::Error::new(ErrorKind::InvalidData, "empty endpoint"))?;
        match scheme {
            #[cfg(unix)]
            "unix" => {
                let generation = parts.next().filter(|s| !s.is_empty()).ok_or_else(|| io::Error::new(ErrorKind::InvalidData, "missing endpoint generation"))?;
                Ok(Self {
                    generation: generation.to_string(),
                    kind: EndpointKind::Unix(window.join(SOCKET_NAME)),
                })
            }
            "tcp" => {
                let _ = window;
                let generation = parts.next().filter(|s| !s.is_empty()).ok_or_else(|| io::Error::new(ErrorKind::InvalidData, "missing endpoint generation"))?;
                let port: u16 = parts
                    .next()
                    .and_then(|value| value.parse().ok())
                    .ok_or_else(|| io::Error::new(ErrorKind::InvalidData, "invalid endpoint port"))?;
                let token = parts.next().filter(|s| !s.is_empty()).ok_or_else(|| io::Error::new(ErrorKind::InvalidData, "missing endpoint token"))?;
                Ok(Self {
                    generation: generation.to_string(),
                    kind: EndpointKind::Tcp {
                        port,
                        token: token.to_string(),
                    },
                })
            }
            _ => Err(io::Error::new(ErrorKind::InvalidData, "unknown endpoint scheme")),
        }
    }
}


enum IpcStream {
    #[cfg(unix)]
    Unix(std::os::unix::net::UnixStream),
    Tcp(TcpStream),
}


impl IpcStream {
    fn connect(endpoint: &EndpointInfo) -> io::Result<Self> {
        match &endpoint.kind {
            #[cfg(unix)]
            EndpointKind::Unix(path) => Ok(Self::Unix(std::os::unix::net::UnixStream::connect(path)?)),
            EndpointKind::Tcp { port, token } => {
                let addr = SocketAddr::from(([127, 0, 0, 1], port.clone()));
                let mut stream = TcpStream::connect(addr)?;
                let _ = stream.set_nodelay(true);
                writeln!(stream, "{token}")?;
                stream.flush()?;
                Ok(Self::Tcp(stream))
            }
        }
    }

    fn try_clone(&self) -> io::Result<Self> {
        match self {
            #[cfg(unix)]
            Self::Unix(stream) => Ok(Self::Unix(stream.try_clone()?)),
            Self::Tcp(stream) => Ok(Self::Tcp(stream.try_clone()?)),
        }
    }

    fn set_read_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
        match self {
            #[cfg(unix)]
            Self::Unix(stream) => stream.set_read_timeout(timeout),
            Self::Tcp(stream) => stream.set_read_timeout(timeout),
        }
    }

    fn set_write_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
        match self {
            #[cfg(unix)]
            Self::Unix(stream) => stream.set_write_timeout(timeout),
            Self::Tcp(stream) => stream.set_write_timeout(timeout),
        }
    }

    fn shutdown(&self) {
        match self {
            #[cfg(unix)]
            Self::Unix(stream) => {
                let _ = stream.shutdown(Shutdown::Both);
            }
            Self::Tcp(stream) => {
                let _ = stream.shutdown(Shutdown::Both);
            }
        }
    }
}


impl Read for IpcStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            #[cfg(unix)]
            Self::Unix(stream) => stream.read(buf),
            Self::Tcp(stream) => stream.read(buf),
        }
    }
}


impl Write for IpcStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            #[cfg(unix)]
            Self::Unix(stream) => stream.write(buf),
            Self::Tcp(stream) => stream.write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            #[cfg(unix)]
            Self::Unix(stream) => stream.flush(),
            Self::Tcp(stream) => stream.flush(),
        }
    }
}


enum IpcListener {
    #[cfg(unix)]
    Unix(std::os::unix::net::UnixListener),
    Tcp {
        listener: TcpListener,
        token: String,
    },
}


impl IpcListener {
    fn bind(window: &Path) -> io::Result<(Self, EndpointInfo)> {
        let generation = unique_name("gen");
        #[cfg(unix)]
        {
            let socket_path = window.join(SOCKET_NAME);
            let _ = fs::remove_file(&socket_path);
            match std::os::unix::net::UnixListener::bind(&socket_path) {
                Ok(listener) => {
                    let info = EndpointInfo {
                        generation,
                        kind: EndpointKind::Unix(socket_path),
                    };
                    publish_endpoint(window, &info)?;
                    return Ok((Self::Unix(listener), info));
                }
                Err(error) => {
                    log::debug!("unix socket bind failed at {}: {error}; falling back to authenticated loopback TCP", socket_path.display());
                }
            }
        }
        let listener = TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0)))?;
        let port = listener.local_addr()?.port();
        let token = random_token();
        let info = EndpointInfo {
            generation,
            kind: EndpointKind::Tcp { port, token: token.clone() },
        };
        publish_endpoint(window, &info)?;
        Ok((Self::Tcp { listener, token }, info))
    }

    fn accept(&self) -> io::Result<IpcStream> {
        match self {
            #[cfg(unix)]
            Self::Unix(listener) => {
                let (stream, _) = listener.accept()?;
                Ok(IpcStream::Unix(stream))
            }
            Self::Tcp { listener, .. } => {
                let (stream, _) = listener.accept()?;
                let _ = stream.set_nodelay(true);
                Ok(IpcStream::Tcp(stream))
            }
        }
    }

    fn expected_token(&self) -> Option<&str> {
        match self {
            #[cfg(unix)]
            Self::Unix(_) => None,
            Self::Tcp { token, .. } => Some(token.as_str()),
        }
    }
}


fn random_token() -> String {
    let a = RandomState::new().hash_one((process::id(), SystemTime::now()));
    let b = RandomState::new().hash_one((&a as *const u64 as usize, unique_name("tok")));
    format!("{a:016x}{b:016x}")
}


fn publish_endpoint(window: &Path, info: &EndpointInfo) -> io::Result<()> {
    let writing = window.join("endpoint.writing");
    write_private_file(&writing, info.encode().as_bytes())?;
    fs::rename(&writing, window.join(ENDPOINT))
}


fn write_private_file(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut options = File::options();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path)?;
    file.write_all(bytes)
}


fn read_endpoint(window: &Path) -> io::Result<Option<EndpointInfo>> {
    match fs::read_to_string(window.join(ENDPOINT)) {
        Ok(text) => Ok(Some(EndpointInfo::decode(window, &text)?)),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}


fn remove_endpoint_files(window: &Path) {
    let _ = fs::remove_file(window.join("endpoint.writing"));
    let _ = fs::remove_file(window.join(ENDPOINT));
    #[cfg(unix)]
    let _ = fs::remove_file(window.join(SOCKET_NAME));
}


fn write_json_line<T: Serialize>(stream: &mut IpcStream, value: &T) -> io::Result<()> {
    let mut bytes = serde_json::to_vec(value).map_err(|error| io::Error::new(ErrorKind::InvalidData, error))?;
    bytes.push(b'\n');
    stream.write_all(&bytes)?;
    stream.flush()
}


fn read_line_trimmed(reader: &mut BufReader<&mut IpcStream>) -> io::Result<String> {
    let mut line = String::new();
    let count = reader.read_line(&mut line)?;
    if count == 0 {
        return Err(io::Error::new(ErrorKind::UnexpectedEof, "IPC peer closed the connection"));
    }
    Ok(line.trim_end_matches(['\r', '\n']).to_string())
}


fn read_wire_request(stream: &mut IpcStream, expected_token: Option<&str>) -> io::Result<WireRequest> {
    let _ = stream.set_read_timeout(Some(HANDSHAKE_TIMEOUT));
    let result = {
        let mut reader = BufReader::new(stream);
        if let Some(expected) = expected_token {
            let received = read_line_trimmed(&mut reader)?;
            if received != expected {
                return Err(io::Error::new(ErrorKind::PermissionDenied, "invalid IPC authentication token"));
            }
        }
        let line = read_line_trimmed(&mut reader)?;
        serde_json::from_str(&line).map_err(|error| io::Error::new(ErrorKind::InvalidData, error))
    };
    result
}


fn read_wire_response(stream: &mut IpcStream) -> io::Result<WireResponse> {
    let mut reader = BufReader::new(stream);
    let line = read_line_trimmed(&mut reader)?;
    serde_json::from_str(&line).map_err(|error| io::Error::new(ErrorKind::InvalidData, error))
}


/// Serde's OS strings preserve paths that contain invalid Unicode.
#[derive(Debug, Serialize, Deserialize)]
struct LaunchOpenFiles {
    a: OsString,
    b: OsString,
    c: Option<OsString>,
    output: Option<OsString>,
    labels: Labels,
    #[serde(default)]
    allow_missing: Vec<Document>,
}


impl LaunchOpenFiles {
    fn new(files: OpenFiles) -> io::Result<Self> {
        Ok(Self {
            a: absolute(files.a)?,
            b: absolute(files.b)?,
            c: files.c.map(absolute).transpose()?,
            output: files.output.map(absolute).transpose()?,
            labels: files.labels,
            allow_missing: files.allow_missing,
        })
    }

    fn from_open_files(files: OpenFiles) -> Self {
        Self {
            a: files.a.into_os_string(),
            b: files.b.into_os_string(),
            c: files.c.map(PathBuf::into_os_string),
            output: files.output.map(PathBuf::into_os_string),
            labels: files.labels,
            allow_missing: files.allow_missing,
        }
    }

    fn into_open_files(self) -> OpenFiles {
        OpenFiles {
            a: self.a.into(),
            b: self.b.into(),
            c: self.c.map(PathBuf::from),
            output: self.output.map(PathBuf::from),
            labels: self.labels,
            allow_missing: self.allow_missing,
        }
    }
}


fn absolute(path: PathBuf) -> io::Result<OsString> {
    std::path::absolute(path).map(PathBuf::into_os_string)
}


/// Serde's OS strings preserve paths that contain invalid Unicode.
#[derive(Debug, Serialize, Deserialize)]
enum LaunchFiles {
    Open(LaunchOpenFiles),
    OpenMany(Vec<LaunchOpenFiles>),
    Prefill(Vec<(Document, OsString)>, Labels),
    Restore {
        #[serde(default)]
        force: bool,
    },
    OpenDialog,
}


impl LaunchFiles {
    fn new(launch: OpenDocument) -> io::Result<Self> {
        match launch {
            OpenDocument::Open(files) => Ok(Self::Open(LaunchOpenFiles::new(files)?)),
            OpenDocument::OpenMany(list) => {
                let items = list
                    .into_iter()
                    .map(LaunchOpenFiles::new)
                    .collect::<io::Result<_>>()?;
                Ok(Self::OpenMany(items))
            }
            OpenDocument::Prefill(paths, labels) => {
                let paths = paths.into_iter().map(|(document, path)| Ok((document, absolute(path)?))).collect::<io::Result<_>>()?;
                Ok(Self::Prefill(paths, labels))
            }
            OpenDocument::Restore { force } => Ok(Self::Restore { force }),
            OpenDocument::OpenDialog => Ok(Self::OpenDialog),
        }
    }

    fn document(self) -> OpenDocument {
        match self {
            Self::Open(files) => OpenDocument::Open(files.into_open_files()),
            Self::OpenMany(list) => OpenDocument::OpenMany(list.into_iter().map(LaunchOpenFiles::into_open_files).collect()),
            Self::Prefill(paths, labels) => OpenDocument::Prefill(paths.into_iter().map(|(document, path)| (document, path.into())).collect(), labels),
            Self::Restore { force } => OpenDocument::Restore { force },
            Self::OpenDialog => OpenDocument::OpenDialog,
        }
    }
}


#[derive(Debug, Serialize, Deserialize)]
struct StoredHandoff {
    tabs: Vec<StoredHandoffTab>,
    active: usize,
    #[serde(default)]
    failed_requests: Vec<String>,
}


#[derive(Debug, Serialize, Deserialize)]
struct StoredHandoffTab {
    document: StoredHandoffDocument,
    required_output: Option<OsString>,
    request_id: Option<String>,
}


#[derive(Debug, Serialize, Deserialize)]
enum StoredHandoffDocument {
    Open(LaunchOpenFiles),
    Prefill(Vec<(Document, OsString)>, Labels),
}


impl StoredHandoff {
    fn from_restart(restart: &RestartRequest) -> Self {
        let tabs = restart
            .tabs
            .iter()
            .map(|tab| StoredHandoffTab {
                document: match &tab.document {
                    HandoffDocument::Open(files) => StoredHandoffDocument::Open(LaunchOpenFiles::from_open_files(files.clone())),
                    HandoffDocument::Prefill(paths, labels) => StoredHandoffDocument::Prefill(
                        paths.iter().map(|(document, path)| (document.clone(), path.clone().into_os_string())).collect(),
                        labels.clone(),
                    ),
                },
                required_output: tab.required_output.clone().map(PathBuf::into_os_string),
                request_id: tab.request_id.clone(),
            })
            .collect();
        Self {
            tabs,
            active: restart.active,
            failed_requests: restart.failed_requests.clone(),
        }
    }
}


impl StoredHandoffDocument {
    fn into_document(self) -> HandoffDocument {
        match self {
            Self::Open(files) => HandoffDocument::Open(files.into_open_files()),
            Self::Prefill(paths, labels) => HandoffDocument::Prefill(
                paths.into_iter().map(|(document, path)| (document, path.into())).collect(),
                labels,
            ),
        }
    }
}


/// Keeps election and request delivery in order. The window holds its own liveness lock and serves requests over event-driven IPC.
#[allow(dead_code)]
pub fn launch(launch: OpenDocument) -> anyhow::Result<bool> {
    submit_with(launch, false, None::<fn(mpsc::Receiver<LaunchEvent>, Waker) -> anyhow::Result<Option<RestartRequest>>>)
}


/// Like `launch`, but runs the GUI directly in this process when no window is running yet instead of spawning a detached child process.
pub fn launch_with<F>(launch: OpenDocument, run_local: F) -> anyhow::Result<bool>
where
    F: FnOnce(mpsc::Receiver<LaunchEvent>, Waker) -> anyhow::Result<Option<RestartRequest>>,
{
    submit_with(launch, false, Some(run_local))
}


/// Starts or activates the main window and shows the Open dialog in front of it.
pub fn open_dialog() -> anyhow::Result<bool> {
    submit_with(OpenDocument::OpenDialog, true, None::<fn(mpsc::Receiver<LaunchEvent>, Waker) -> anyhow::Result<Option<RestartRequest>>>)
}


/// Like `open_dialog`, but runs the GUI directly in this process when no window is running yet.
pub fn open_dialog_with<F>(run_local: F) -> anyhow::Result<bool>
where
    F: FnOnce(mpsc::Receiver<LaunchEvent>, Waker) -> anyhow::Result<Option<RestartRequest>>,
{
    submit_with(OpenDocument::OpenDialog, true, Some(run_local))
}


/// Asks the window, starting it if there is none, to reopen saved tabs. False when the setting is off (unless `force` is set) or none were opened.
pub fn restore_tabs(force: bool) -> anyhow::Result<bool> {
    submit_with(OpenDocument::Restore { force }, true, None::<fn(mpsc::Receiver<LaunchEvent>, Waker) -> anyhow::Result<Option<RestartRequest>>>)
}


/// Like `restore_tabs`, but runs the GUI directly in this process when no window is running yet.
pub fn restore_tabs_with<F>(force: bool, run_local: F) -> anyhow::Result<bool>
where
    F: FnOnce(mpsc::Receiver<LaunchEvent>, Waker) -> anyhow::Result<Option<RestartRequest>>,
{
    submit_with(OpenDocument::Restore { force }, true, Some(run_local))
}


pub fn has_window() -> io::Result<bool> {
    let Some(cache) = dirs::cache_dir() else {
        return Ok(false);
    };
    current_window(&cache.join("kdiff4").join("instance-v2")).map(|window| window.is_some())
}


fn submit_with<F>(launch: OpenDocument, dispatched: bool, mut run_local: Option<F>) -> anyhow::Result<bool>
where
    F: FnOnce(mpsc::Receiver<LaunchEvent>, Waker) -> anyhow::Result<Option<RestartRequest>>,
{
    let document = LaunchFiles::new(launch).context("cannot resolve launch paths")?;
    let watch_caller = !dispatched;
    let request = Invocation { document, dispatched };
    let mut json: Option<Vec<u8>> = None;
    let cache = dirs::cache_dir().context("no per-user cache directory for the running window")?;
    let root = cache.join("kdiff4").join("instance-v2");
    private_dir(&root).context("cannot create the window directory")?;
    for _ in 0..2 {
        let gate = lock_file(&root.join("election")).context("cannot open the window election lock")?;
        gate.lock().context("cannot acquire the window election lock")?;
        let (window, pending, guard) = match current_window(&root).context("cannot find the running window")? {
            Some(window) => {
                let bytes = match &json {
                    Some(bytes) => bytes.as_slice(),
                    None => json.insert(serde_json::to_vec(&request).context("cannot encode launch request")?).as_slice(),
                };
                match PendingRequest::submit_live(&window, bytes, watch_caller) {
                    Ok(pending) => (window, pending, None),
                    Err(error) if is_window_gone(&error) && !live(&window)? => continue,
                    Err(error) => return Err(error).context("cannot send files to the window"),
                }
            }
            None => {
                if let Some(run_local) = run_local.take() {
                    let request_id = unique_name("open");
                    let name = unique_name("window");
                    let window = root.join(&name);
                    private_dir(&window).context("cannot create the window directory")?;
                    let started: anyhow::Result<LocalServer> = (|| {
                        let local = Server::start_local(window.clone(), request_id, request.document.document(), dispatched, watch_caller)
                            .context("cannot start the local window server")?;
                        fs::write(root.join("current"), &name).context("cannot publish the running window")?;
                        Ok(local)
                    })();
                    let local = match started {
                        Ok(local) => local,
                        Err(error) => {
                            let _ = fs::remove_file(window.join(LIVE));
                            remove_endpoint_files(&window);
                            let _ = fs::remove_dir(&window);
                            return Err(error);
                        }
                    };
                    drop(gate);
                    let LocalServer { server, incoming, waker, local_result, request } = local;
                    match run_local(incoming, waker) {
                        Ok(None) => {
                            drop(server);
                            let success = local_result.recv().unwrap_or(false);
                            drop(request);
                            return Ok(success);
                        }
                        Ok(Some(restart)) => {
                            let handed_off = restart.tabs.iter().any(|tab| tab.request_id.as_deref() == Some(request.request_id.as_str()));
                            server.hand_off(restart)?;
                            if !handed_off {
                                let success = local_result.recv().unwrap_or(false);
                                drop(request);
                                return Ok(success);
                            }
                            drop(local_result);
                            return request
                                .wait(&window)
                                .context("cannot receive the tab result")?
                                .ok_or_else(|| anyhow::anyhow!("the window closed before it could open the files"));
                        }
                        Err(error) => {
                            drop(server);
                            drop(request);
                            return Err(error);
                        }
                    }
                }
                let bytes = match &json {
                    Some(bytes) => bytes.as_slice(),
                    None => json.insert(serde_json::to_vec(&request).context("cannot encode launch request")?).as_slice(),
                };
                let (window, pending, guard) = start_window(&root, bytes, watch_caller).context("cannot start the Kdiff4 window")?;
                (window, pending, Some(guard))
            }
        };
        drop(gate);
        if let Some(success) = pending.wait(&window).context("cannot receive the tab result")? {
            if let Some(guard) = guard {
                let _ = guard.release();
            }
            return Ok(success);
        }
    }
    anyhow::bail!("the window closed before it could open the files");
}


fn is_window_gone(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        ErrorKind::NotFound | ErrorKind::ConnectionRefused | ErrorKind::ConnectionReset | ErrorKind::BrokenPipe | ErrorKind::UnexpectedEof
    )
}


fn private_dir(path: &Path) -> io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(path)
}


fn lock_file(path: &Path) -> io::Result<File> {
    let mut options = File::options();
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path)
}


fn file_locked(path: &Path) -> io::Result<bool> {
    let lock = match File::options().read(true).write(true).open(path) {
        Ok(lock) => lock,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
    };
    match lock.try_lock() {
        Ok(()) => Ok(false),
        Err(TryLockError::WouldBlock) => Ok(true),
        Err(TryLockError::Error(error)) => Err(error),
    }
}


/// Checks `live`, then `live-handoff`, then `live` again so an OS preemption during update handoff never falsely reports the window dead.
fn live(window: &Path) -> io::Result<bool> {
    Ok(file_locked(&window.join(LIVE))? || file_locked(&window.join(LIVE_HANDOFF))? || file_locked(&window.join(LIVE))?)
}


fn is_valid_request_id(id: &str) -> bool {
    id.strip_prefix("open-").is_some_and(|rest| !rest.is_empty() && rest.bytes().all(|byte| byte.is_ascii_digit() || byte == b'-'))
}


fn caller_lock_path(window: &Path, request_id: &str) -> PathBuf {
    window.join(format!("{CALLER_PREFIX}{request_id}"))
}


fn caller_alive(window: &Path, request_id: &str) -> io::Result<bool> {
    file_locked(&caller_lock_path(window, request_id))
}


fn current_window(root: &Path) -> io::Result<Option<PathBuf>> {
    let name = match fs::read_to_string(root.join("current")) {
        Ok(name) => name,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    if !name.strip_prefix("window-").is_some_and(|id| !id.is_empty() && id.bytes().all(|byte| byte.is_ascii_digit() || byte == b'-')) {
        return Ok(None);
    }
    let window = root.join(name);
    Ok(live(&window)?.then_some(window))
}


fn unique_name(prefix: &str) -> String {
    static NEXT_ID: AtomicU64 = AtomicU64::new(0);
    let time = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos();
    let sequence = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    format!("{prefix}-{time}-{}-{sequence}", process::id())
}


fn detach_child(command: &mut process::Command) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;

        const DETACHED_PROCESS: u32 = 0x0000_0008;
        command.creation_flags(DETACHED_PROCESS);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;

        command.process_group(0);
    }
}


fn start_window(root: &Path, json: &[u8], watch_caller: bool) -> anyhow::Result<(PathBuf, PendingRequest, interrupt::ChildGuard)> {
    let name = unique_name("window");
    let window = root.join(&name);
    private_dir(&window)?;
    let started: anyhow::Result<_> = (|| {
        let pending = PendingRequest::publish_startup(&window, json, watch_caller)?;
        let mut command = process::Command::new(std::env::current_exe()?);
        command.env(SERVER_ENV, &window).env_remove(RESTORE_TABS_ENV).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
        detach_child(&mut command);
        let mut guard = interrupt::ChildGuard::new(command.spawn()?);
        await_window(&window, guard.child_mut())?;
        fs::write(root.join("current"), name)?;
        Ok((pending, guard))
    })();
    if started.is_err() {
        let _ = fs::remove_file(window.join(STARTUP));
        let _ = fs::remove_file(window.join("startup.writing"));
        let _ = fs::remove_file(window.join(LIVE));
        remove_endpoint_files(&window);
        let _ = fs::remove_dir(&window);
    }
    let (pending, guard) = started?;
    Ok((window, pending, guard))
}


fn await_window(window: &Path, child: &mut Child) -> anyhow::Result<()> {
    let start = Instant::now();
    while !live(window)? || read_endpoint(window)?.is_none() {
        if let Some(status) = child.try_wait()? {
            anyhow::bail!("the window process exited during startup ({status})");
        }
        anyhow::ensure!(start.elapsed() < START_TIMEOUT, "the window process did not start in time");
        thread::sleep(STARTUP_WAIT_INTERVAL);
    }
    Ok(())
}


/// Waits for `<window>/endpoint` to appear (with a generation other than `skip_generation`, if set) while the window stays live.
fn connect_live_endpoint(window: &Path, skip_generation: Option<&str>) -> io::Result<Option<(IpcStream, String)>> {
    let start = Instant::now();
    loop {
        if let Ok(Some(info)) = read_endpoint(window)
            && skip_generation.is_none_or(|old| info.generation != old)
        {
            match IpcStream::connect(&info) {
                Ok(stream) => return Ok(Some((stream, info.generation))),
                Err(error) if is_window_gone(&error) => {}
                Err(error) => return Err(error),
            }
        }
        if !live(window)? {
            return Ok(None);
        }
        if start.elapsed() >= START_TIMEOUT {
            return Err(io::Error::new(ErrorKind::TimedOut, "the window IPC endpoint did not become ready in time"));
        }
        thread::sleep(STARTUP_WAIT_INTERVAL);
    }
}


struct PendingRequest {
    window: PathBuf,
    request_id: String,
    /// Held for waiting CLI launches so `Server::start` can check caller liveness once across an update-restart gap or startup handoff. Never polled during normal runtime.
    caller: Option<File>,
    /// Active event-driven IPC connection to the window, together with that server's endpoint generation.
    connection: Option<(IpcStream, String)>,
    /// True when this request was published via `startup.json` before spawning a new window.
    startup: bool,
}


impl PendingRequest {
    /// Connects to an already-running window over IPC and sends the invocation immediately.
    fn submit_live(window: &Path, json: &[u8], watch_caller: bool) -> io::Result<Self> {
        let invocation: Invocation = serde_json::from_slice(json).map_err(|error| io::Error::new(ErrorKind::InvalidData, error))?;
        let request_id = unique_name("open");
        let caller = if watch_caller {
            let file = lock_file(&caller_lock_path(window, &request_id))?;
            file.lock()?;
            Some(file)
        } else {
            None
        };
        let mut pending = Self {
            window: window.to_path_buf(),
            request_id: request_id.clone(),
            caller,
            connection: None,
            startup: false,
        };
        let Some((mut stream, generation)) = connect_live_endpoint(window, None)? else {
            return Err(io::Error::new(ErrorKind::NotFound, "window is no longer live"));
        };
        write_json_line(&mut stream, &WireRequest::Submit { request_id, invocation })?;
        pending.connection = Some((stream, generation));
        Ok(pending)
    }

    /// Writes `startup.json` before spawning a brand-new window so `Server::start` queues the tab synchronously before the GUI draws its first frame.
    fn publish_startup(window: &Path, json: &[u8], watch_caller: bool) -> io::Result<Self> {
        let invocation: Invocation = serde_json::from_slice(json).map_err(|error| io::Error::new(ErrorKind::InvalidData, error))?;
        let request_id = unique_name("open");
        let caller = if watch_caller {
            let file = lock_file(&caller_lock_path(window, &request_id))?;
            file.lock()?;
            Some(file)
        } else {
            None
        };
        let payload = StartupInvocation {
            request_id: request_id.clone(),
            invocation,
        };
        let encoded = serde_json::to_vec(&payload).map_err(|error| io::Error::new(ErrorKind::InvalidData, error))?;
        let writing = window.join("startup.writing");
        write_private_file(&writing, &encoded)?;
        fs::rename(&writing, window.join(STARTUP))?;
        Ok(Self {
            window: window.to_path_buf(),
            request_id,
            caller,
            connection: None,
            startup: true,
        })
    }

    /// Blocks on the IPC socket until the tab completes (0% CPU, zero polling), automatically re-attaching after an in-place update handoff.
    fn wait(mut self, window: &Path) -> io::Result<Option<bool>> {
        let mut skip_generation: Option<String> = None;
        loop {
            let (mut stream, generation) = match self.connection.take() {
                Some(connection) => connection,
                None => match connect_live_endpoint(window, skip_generation.as_deref())? {
                    Some((mut stream, generation)) => {
                        write_json_line(&mut stream, &WireRequest::Attach { request_id: self.request_id.clone() })?;
                        (stream, generation)
                    }
                    None => {
                        if self.startup && window.join(STARTUP).try_exists()? {
                            return Ok(None);
                        }
                        return Err(io::Error::other("the window stopped before the tab finished"));
                    }
                },
            };
            match read_wire_response(&mut stream) {
                Ok(WireResponse::Result(success)) => return Ok(Some(success)),
                Ok(WireResponse::Retry) => return Ok(None),
                Ok(WireResponse::Lost) => return Err(io::Error::other("the tab result was lost")),
                Ok(WireResponse::Handoff) => {
                    skip_generation = Some(generation);
                }
                Err(error) => {
                    if !live(window)? {
                        return Err(io::Error::other("the window stopped before the tab finished"));
                    }
                    return Err(error);
                }
            }
        }
    }
}


impl Drop for PendingRequest {
    fn drop(&mut self) {
        drop(self.connection.take());
        drop(self.caller.take());
        let _ = fs::remove_file(caller_lock_path(&self.window, &self.request_id));
        if self.startup {
            let _ = fs::remove_file(self.window.join(STARTUP));
        }
        let _ = fs::remove_dir(&self.window);
    }
}


enum ServerEvent {
    Connection(IpcStream),
    Completed { request_id: String, ok: bool },
    CallerGone { request_id: String },
    Stop { handoff: bool },
}


struct PendingLaunch {
    dispatched: bool,
    stream: Option<IpcStream>,
    completed: Option<bool>,
    canceled: Option<Arc<AtomicBool>>,
}


pub enum ServerStart {
    Started {
        server: Server,
        incoming: mpsc::Receiver<LaunchEvent>,
        waker: Waker,
    },
    /// Every handed-off tab belonged to a CLI launcher that died during the restart and no new requests arrived.
    AllCanceled,
}


pub struct LocalServer {
    pub server: Server,
    pub incoming: mpsc::Receiver<LaunchEvent>,
    pub waker: Waker,
    pub local_result: mpsc::Receiver<bool>,
    request: PendingRequest,
}


struct WorkerExit {
    lock: File,
    pending: HashMap<String, PendingLaunch>,
}


/// Accepts launch requests over OS-native IPC and tracks caller liveness and tab results without polling.
pub struct Server {
    window: PathBuf,
    endpoint: EndpointInfo,
    stopping: Arc<AtomicBool>,
    events: mpsc::Sender<ServerEvent>,
    acceptor: Option<JoinHandle<()>>,
    worker: Option<JoinHandle<Option<WorkerExit>>>,
}


impl Server {
    fn spawn_ipc(
        window: PathBuf,
        lock: File,
        incoming: mpsc::Sender<LaunchEvent>,
        wake: Waker,
        events_tx: mpsc::Sender<ServerEvent>,
        events_rx: mpsc::Receiver<ServerEvent>,
        mut pending: HashMap<String, PendingLaunch>,
    ) -> io::Result<Self> {
        let (listener, endpoint) = IpcListener::bind(&window)?;
        let expected_token = listener.expected_token().map(str::to_string);
        let stopping = Arc::new(AtomicBool::new(false));
        let accept_stopping = stopping.clone();
        let accept_events = events_tx.clone();
        let acceptor = thread::Builder::new().name("kdiff4-ipc-accept".to_string()).spawn(move || {
            accept_connections(|| listener.accept(), &accept_stopping, &accept_events);
        })?;

        let worker_window = window.clone();
        let worker_events_tx = events_tx.clone();
        let worker = thread::Builder::new().name("kdiff4-launches".to_string()).spawn(move || {
            let mut handoff = false;
            while let Ok(event) = events_rx.recv() {
                match event {
                    ServerEvent::Connection(stream) => {
                        handle_connection(stream, expected_token.as_deref(), &incoming, &wake, &worker_events_tx, &mut pending);
                    }
                    ServerEvent::Completed { request_id, ok } => {
                        finish_pending(&worker_window, &mut pending, &request_id, ok);
                    }
                    ServerEvent::CallerGone { request_id } => {
                        cancel_pending(&worker_window, &mut pending, &request_id, &wake);
                    }
                    ServerEvent::Stop { handoff: is_handoff } => {
                        handoff = is_handoff;
                        break;
                    }
                }
            }
            if handoff {
                drain_ready_completions(&worker_window, &events_rx, &mut pending);
                return Some(WorkerExit { lock, pending });
            }
            // Flush completions that were sent just before `Server::drop` ran.
            let deadline = Instant::now() + DROP_FLUSH_TIMEOUT;
            while pending.values().any(|entry| entry.stream.is_some()) {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    break;
                }
                match events_rx.recv_timeout(remaining) {
                    Ok(ServerEvent::Completed { request_id, ok }) => finish_pending(&worker_window, &mut pending, &request_id, ok),
                    Ok(ServerEvent::CallerGone { request_id }) => cancel_pending(&worker_window, &mut pending, &request_id, &wake),
                    Ok(_) => {}
                    Err(_) => break,
                }
            }
            for (request_id, mut entry) in pending.drain() {
                if let Some(mut stream) = entry.stream.take() {
                    let ok = entry.completed.unwrap_or(false);
                    let _ = write_json_line(&mut stream, &WireResponse::Result(ok));
                    stream.shutdown();
                }
                let _ = fs::remove_file(caller_lock_path(&worker_window, &request_id));
            }
            remove_endpoint_files(&worker_window);
            drop(lock);
            let _ = fs::remove_file(worker_window.join(LIVE));
            let _ = fs::remove_file(worker_window.join(LIVE_HANDOFF));
            let _ = fs::remove_file(worker_window.join(HANDOFF));
            let _ = fs::remove_file(worker_window.join(STARTUP));
            let _ = fs::remove_dir(worker_window);
            None
        })?;

        Ok(Self {
            window,
            endpoint,
            stopping,
            events: events_tx,
            acceptor: Some(acceptor),
            worker: Some(worker),
        })
    }

    /// Starts an IPC server directly in the launching process and queues its own launch request without writing `startup.json` or spawning a child process.
    pub fn start_local(window: PathBuf, request_id: String, document: OpenDocument, dispatched: bool, watch_caller: bool) -> io::Result<LocalServer> {
        if !is_valid_request_id(&request_id) {
            return Err(io::Error::new(ErrorKind::InvalidInput, "invalid launch request id"));
        }
        let lock = lock_file(&window.join(LIVE))?;
        lock.lock()?;
        let caller = if watch_caller {
            let file = lock_file(&caller_lock_path(&window, &request_id))?;
            file.lock()?;
            Some(file)
        } else {
            None
        };
        let (incoming, requests) = mpsc::channel();
        let waker: Waker = Arc::default();
        let (events_tx, events_rx) = mpsc::channel();
        let mut pending: HashMap<String, PendingLaunch> = HashMap::new();
        let (local_tx, local_rx) = mpsc::channel();
        let (completion, completion_rx, canceled) = make_completion(&request_id, dispatched);
        if incoming.send(LaunchEvent::Request(OpenRequest { document, completion })).is_err() {
            return Err(io::Error::other("cannot queue local launch request"));
        }
        spawn_completion_bridge(request_id.clone(), completion_rx, events_tx.clone(), Some(local_tx));
        pending.insert(
            request_id.clone(),
            PendingLaunch {
                dispatched,
                stream: None,
                completed: None,
                canceled,
            },
        );
        let server = match Self::spawn_ipc(window.clone(), lock, incoming, waker.clone(), events_tx, events_rx, pending) {
            Ok(server) => server,
            Err(error) => {
                drop(caller);
                let _ = fs::remove_file(caller_lock_path(&window, &request_id));
                remove_endpoint_files(&window);
                let _ = fs::remove_file(window.join(LIVE));
                return Err(error);
            }
        };
        Ok(LocalServer {
            server,
            incoming: requests,
            waker,
            local_result: local_rx,
            request: PendingRequest {
                window,
                request_id,
                caller,
                connection: None,
                startup: false,
            },
        })
    }

    pub fn start(window: PathBuf) -> io::Result<ServerStart> {
        let (incoming, requests) = mpsc::channel();
        let waker: Waker = Arc::default();
        let wake = waker.clone();
        let handoff_path = window.join(HANDOFF);
        let (lock, handoff) = if handoff_path.try_exists()? {
            let handoff_lock = lock_file(&window.join(LIVE_HANDOFF))?;
            handoff_lock.lock()?;
            let live_lock = lock_file(&window.join(LIVE))?;
            live_lock.lock()?;
            drop(handoff_lock);
            let payload = read_handoff(&handoff_path);
            let _ = fs::remove_file(&handoff_path);
            (live_lock, Some(payload))
        } else {
            let live_lock = lock_file(&window.join(LIVE))?;
            live_lock.lock()?;
            (live_lock, None)
        };

        let (events_tx, events_rx) = mpsc::channel();
        let mut pending: HashMap<String, PendingLaunch> = HashMap::new();
        // Startup requests and update handoffs are read synchronously before the GUI draws.
        let all_canceled = match handoff {
            Some(Ok(stored)) => apply_handoff(&window, stored, &incoming, &events_tx, &mut pending)?,
            Some(Err(error)) => {
                log::error!("cannot read update handoff state: {error:#}");
                let (result, _) = mpsc::channel();
                let _ = incoming.send(LaunchEvent::Request(OpenRequest {
                    document: OpenDocument::OpenDialog,
                    completion: OpenCompletion::Dispatched { result },
                }));
                false
            }
            None => false,
        };
        let had_startup = read_startup_request(&window, &incoming, &events_tx, &mut pending)?;
        if all_canceled && !had_startup {
            drop(lock);
            let _ = fs::remove_file(window.join(LIVE));
            let _ = fs::remove_file(window.join(LIVE_HANDOFF));
            remove_endpoint_files(&window);
            let _ = fs::remove_dir(&window);
            return Ok(ServerStart::AllCanceled);
        }

        let server = Self::spawn_ipc(window, lock, incoming, wake, events_tx, events_rx, pending)?;
        Ok(ServerStart::Started {
            server,
            incoming: requests,
            waker,
        })
    }

    fn stop_acceptor(&mut self) {
        self.stopping.store(true, Ordering::Release);
        let Some(acceptor) = self.acceptor.take() else {
            return;
        };
        if let Ok(mut stream) = IpcStream::connect(&self.endpoint) {
            let _ = stream.set_write_timeout(Some(Duration::from_millis(200)));
            let _ = write_json_line(&mut stream, &WireRequest::Shutdown);
            stream.shutdown();
        }
        if acceptor.join().is_err() {
            log::error!("IPC accept thread panicked");
        }
    }

    /// Stops accepting requests, notifies waiting CLI clients that an update handoff is starting, writes `handoff.json`, removes the old endpoint, and returns the held `live` lock plus kept request IDs.
    fn prepare_handoff(&mut self, stored: &StoredHandoff) -> anyhow::Result<(File, Vec<String>)> {
        self.stop_acceptor();
        let _ = self.events.send(ServerEvent::Stop { handoff: true });
        let Some(worker) = self.worker.take() else {
            anyhow::bail!("launch worker already stopped");
        };
        let Some(WorkerExit { lock, pending }) = worker.join().map_err(|_| anyhow::anyhow!("launch worker panicked"))? else {
            anyhow::bail!("launch worker exited before update handoff");
        };
        let handed_off_ids: HashSet<&str> = stored
            .tabs
            .iter()
            .filter_map(|tab| tab.request_id.as_deref())
            .collect();
        let mut kept_ids = Vec::new();
        for (request_id, mut entry) in pending {
            if handed_off_ids.contains(request_id.as_str()) {
                if let Some(mut stream) = entry.stream.take() {
                    let _ = write_json_line(&mut stream, &WireResponse::Handoff);
                    stream.shutdown();
                }
                kept_ids.push(request_id);
                continue;
            }
            if let Some(mut stream) = entry.stream.take() {
                let response = match entry.completed {
                    Some(ok) => WireResponse::Result(ok),
                    None => WireResponse::Retry,
                };
                let _ = write_json_line(&mut stream, &response);
                stream.shutdown();
            }
            let _ = fs::remove_file(caller_lock_path(&self.window, &request_id));
        }
        // Remove the old endpoint before publishing `handoff.json` so reconnecting clients never connect to a dead socket.
        remove_endpoint_files(&self.window);
        let json = serde_json::to_vec(stored).context("cannot encode update handoff state")?;
        let writing = self.window.join("handoff.writing");
        write_private_file(&writing, &json).context("cannot write update handoff state")?;
        fs::rename(&writing, self.window.join(HANDOFF)).context("cannot publish update handoff state")?;
        Ok((lock, kept_ids))
    }

    /// Hands this window directory, its open tabs and any waiting CLI launchers over to the updated executable with no gap in window liveness.
    pub fn hand_off(mut self, restart: RestartRequest) -> anyhow::Result<()> {
        let stored = StoredHandoff::from_restart(&restart);
        let (lock, kept_ids) = self.prepare_handoff(&stored)?;
        let handed_off: anyhow::Result<()> = (|| {
            let mut command = process::Command::new(&restart.exe);
            command
                .env(SERVER_ENV, &self.window)
                .env_remove(RESTORE_TABS_ENV)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            detach_child(&mut command);
            let mut child = command.spawn().with_context(|| format!("cannot restart {}", restart.exe.display()))?;
            await_handoff(&self.window, &mut child)?;
            Ok(())
        })();
        if let Err(error) = handed_off {
            let _ = fs::remove_file(self.window.join("handoff.writing"));
            let _ = fs::remove_file(self.window.join(HANDOFF));
            for request_id in kept_ids {
                let _ = fs::remove_file(caller_lock_path(&self.window, &request_id));
            }
            drop(lock);
            let _ = fs::remove_file(self.window.join(LIVE));
            let _ = fs::remove_file(self.window.join(LIVE_HANDOFF));
            let _ = fs::remove_dir(&self.window);
            return Err(error);
        }
        drop(lock);
        drop(restart);
        Ok(())
    }
}


impl Drop for Server {
    fn drop(&mut self) {
        self.stop_acceptor();
        let _ = self.events.send(ServerEvent::Stop { handoff: false });
        if let Some(worker) = self.worker.take() && worker.join().is_err() {
            log::error!("launch worker panicked");
        }
    }
}


/// Passes connections on until the server stops. A failed accept, such as a client that disconnected before it was accepted, is retried, so it doesn't end the window's listening.
fn accept_connections(mut accept: impl FnMut() -> io::Result<IpcStream>, stopping: &AtomicBool, events: &mpsc::Sender<ServerEvent>) {
    let mut failures = 0;
    loop {
        let accepted = accept();
        if stopping.load(Ordering::Acquire) {
            if let Ok(stream) = accepted {
                stream.shutdown();
            }
            return;
        }
        match accepted {
            Ok(stream) => {
                failures = 0;
                if events.send(ServerEvent::Connection(stream)).is_err() {
                    return;
                }
            }
            Err(error) => {
                failures += 1;
                if failures == MAX_ACCEPT_FAILURES {
                    log::error!("IPC accept keeps failing, no longer listening for launches: {error}");
                    return;
                }
                if failures == 1 {
                    log::warn!("IPC accept failed, retrying: {error}");
                }
                thread::sleep(ACCEPT_RETRY_INTERVAL);
            }
        }
    }
}


fn await_handoff(window: &Path, child: &mut Child) -> anyhow::Result<()> {
    let start = Instant::now();
    let handoff_lock = window.join(LIVE_HANDOFF);
    while !file_locked(&handoff_lock)? {
        if let Some(status) = child.try_wait()? {
            anyhow::bail!("the updated window process exited during startup ({status})");
        }
        anyhow::ensure!(start.elapsed() < START_TIMEOUT, "the updated window process did not take over in time");
        thread::sleep(STARTUP_WAIT_INTERVAL);
    }
    Ok(())
}


fn read_handoff(path: &Path) -> anyhow::Result<StoredHandoff> {
    Ok(serde_json::from_slice(&fs::read(path)?)?)
}


fn make_completion(request_id: &str, dispatched: bool) -> (OpenCompletion, mpsc::Receiver<bool>, Option<Arc<AtomicBool>>) {
    let (completion_tx, completion_rx) = mpsc::channel();
    if dispatched {
        (OpenCompletion::Dispatched { result: completion_tx }, completion_rx, None)
    } else {
        let flag = Arc::new(AtomicBool::new(false));
        (
            OpenCompletion::TabClosed {
                request_id: request_id.to_string(),
                result: completion_tx,
                canceled: flag.clone(),
            },
            completion_rx,
            Some(flag),
        )
    }
}


fn spawn_completion_bridge(request_id: String, completion: mpsc::Receiver<bool>, events: mpsc::Sender<ServerEvent>, local: Option<mpsc::Sender<bool>>) {
    let _ = thread::Builder::new().name("kdiff4-tab-done".to_string()).spawn(move || {
        let ok = completion.recv().unwrap_or(false);
        if let Some(local) = local {
            let _ = local.send(ok);
        }
        let _ = events.send(ServerEvent::Completed { request_id, ok });
    });
}


fn spawn_eof_watcher(request_id: String, mut reader: IpcStream, events: mpsc::Sender<ServerEvent>) {
    let _ = reader.set_read_timeout(None);
    let _ = thread::Builder::new().name("kdiff4-ipc-eof".to_string()).spawn(move || {
        let mut buf = [0u8; 16];
        loop {
            match reader.read(&mut buf) {
                Ok(0) => break,
                Ok(_) => {}
                Err(error) if error.kind() == ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
        let _ = events.send(ServerEvent::CallerGone { request_id });
    });
}


fn handle_connection(
    mut stream: IpcStream,
    expected_token: Option<&str>,
    incoming: &mpsc::Sender<LaunchEvent>,
    wake: &Waker,
    events: &mpsc::Sender<ServerEvent>,
    pending: &mut HashMap<String, PendingLaunch>,
) {
    let request = match read_wire_request(&mut stream, expected_token) {
        Ok(request) => request,
        Err(error) => {
            log::debug!("ignoring invalid IPC connection: {error}");
            stream.shutdown();
            return;
        }
    };
    let _ = stream.set_read_timeout(None);
    match request {
        WireRequest::Shutdown => {
            stream.shutdown();
        }
        WireRequest::Submit { request_id, invocation } => {
            if !is_valid_request_id(&request_id) {
                let _ = write_json_line(&mut stream, &WireResponse::Lost);
                stream.shutdown();
                return;
            }
            let dispatched = invocation.dispatched;
            let document = invocation.document.document();
            log::info!("launch: {document:?}");
            let (completion, completion_rx, canceled) = make_completion(&request_id, dispatched);
            if incoming.send(LaunchEvent::Request(OpenRequest { document, completion })).is_err() {
                let _ = write_json_line(&mut stream, &WireResponse::Retry);
                stream.shutdown();
                return;
            }
            if let Some(wake) = wake.get() {
                wake();
            }
            spawn_completion_bridge(request_id.clone(), completion_rx, events.clone(), None);
            if !dispatched {
                match stream.try_clone() {
                    Ok(reader) => spawn_eof_watcher(request_id.clone(), reader, events.clone()),
                    Err(error) => log::warn!("cannot monitor IPC caller disconnect: {error}"),
                }
            }
            pending.insert(
                request_id,
                PendingLaunch {
                    dispatched,
                    stream: Some(stream),
                    completed: None,
                    canceled,
                },
            );
        }
        WireRequest::Attach { request_id } => {
            let Some(entry) = pending.get_mut(&request_id) else {
                let _ = write_json_line(&mut stream, &WireResponse::Lost);
                stream.shutdown();
                return;
            };
            if let Some(ok) = entry.completed {
                pending.remove(&request_id);
                let _ = write_json_line(&mut stream, &WireResponse::Result(ok));
                stream.shutdown();
                return;
            }
            if !entry.dispatched {
                match stream.try_clone() {
                    Ok(reader) => spawn_eof_watcher(request_id.clone(), reader, events.clone()),
                    Err(error) => log::warn!("cannot monitor re-attached IPC caller disconnect: {error}"),
                }
            }
            entry.stream = Some(stream);
        }
    }
}


fn finish_pending(window: &Path, pending: &mut HashMap<String, PendingLaunch>, request_id: &str, ok: bool) {
    let Some(entry) = pending.get_mut(request_id) else {
        return;
    };
    entry.completed = Some(ok);
    if let Some(mut stream) = entry.stream.take() {
        pending.remove(request_id);
        let _ = write_json_line(&mut stream, &WireResponse::Result(ok));
        stream.shutdown();
        let _ = fs::remove_file(caller_lock_path(window, request_id));
    }
}


fn cancel_pending(window: &Path, pending: &mut HashMap<String, PendingLaunch>, request_id: &str, wake: &Waker) {
    let should_cancel = pending
        .get(request_id)
        .is_some_and(|entry| entry.completed.is_none() && entry.stream.is_some());
    if !should_cancel {
        return;
    }
    let Some(mut entry) = pending.remove(request_id) else {
        return;
    };
    if let Some(stream) = entry.stream.take() {
        stream.shutdown();
    }
    let _ = fs::remove_file(caller_lock_path(window, request_id));
    if let Some(canceled) = entry.canceled {
        canceled.store(true, Ordering::Release);
        if let Some(wake) = wake.get() {
            wake();
        }
    }
}


fn drain_ready_completions(window: &Path, events_rx: &mpsc::Receiver<ServerEvent>, pending: &mut HashMap<String, PendingLaunch>) {
    while let Ok(event) = events_rx.try_recv() {
        if let ServerEvent::Completed { request_id, ok } = event {
            finish_pending(window, pending, &request_id, ok);
        }
    }
}


/// Reads a startup request written before spawning a new window so it is queued before the GUI draws.
fn read_startup_request(
    window: &Path,
    incoming: &mpsc::Sender<LaunchEvent>,
    events: &mpsc::Sender<ServerEvent>,
    pending: &mut HashMap<String, PendingLaunch>,
) -> io::Result<bool> {
    let path = window.join(STARTUP);
    let bytes = match fs::read(&path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
    };
    let _ = fs::remove_file(&path);
    let StartupInvocation { request_id, invocation } = match serde_json::from_slice(&bytes) {
        Ok(payload) => payload,
        Err(error) => {
            log::error!("cannot read startup launch request: {error:#}");
            return Ok(false);
        }
    };
    if !is_valid_request_id(&request_id) {
        return Ok(false);
    }
    let dispatched = invocation.dispatched;
    if !dispatched && !caller_alive(window, &request_id)? {
        let _ = fs::remove_file(caller_lock_path(window, &request_id));
        return Ok(false);
    }
    let document = invocation.document.document();
    log::info!("launch: {document:?}");
    let (completion, completion_rx, canceled) = make_completion(&request_id, dispatched);
    if incoming.send(LaunchEvent::Request(OpenRequest { document, completion })).is_err() {
        return Ok(false);
    }
    spawn_completion_bridge(request_id.clone(), completion_rx, events.clone(), None);
    pending.insert(
        request_id,
        PendingLaunch {
            dispatched,
            stream: None,
            completed: None,
            canceled,
        },
    );
    Ok(true)
}


/// Re-attaches waiting CLI callers from `stored` and queues `LaunchEvent::Handoff` (or `OpenDialog` when the previous window had no open tabs). Returns `true` when every handed-off tab had a CLI caller that already died.
fn apply_handoff(
    window: &Path,
    stored: StoredHandoff,
    incoming: &mpsc::Sender<LaunchEvent>,
    events: &mpsc::Sender<ServerEvent>,
    pending: &mut HashMap<String, PendingLaunch>,
) -> io::Result<bool> {
    if stored.tabs.is_empty() {
        let (result, _) = mpsc::channel();
        let _ = incoming.send(LaunchEvent::Request(OpenRequest {
            document: OpenDocument::OpenDialog,
            completion: OpenCompletion::Dispatched { result },
        }));
        return Ok(false);
    }
    let failed_set: HashSet<&str> = stored.failed_requests.iter().map(String::as_str).collect();
    let mut request_groups: HashMap<String, Option<usize>> = HashMap::new();
    let mut completions = Vec::new();
    let mut restored_tabs = Vec::new();
    let mut new_active = 0usize;
    for (index, tab) in stored.tabs.into_iter().enumerate() {
        let completion_group = match tab.request_id {
            Some(request_id) => {
                let entry = if let Some(existing) = request_groups.get(&request_id) {
                    existing.clone()
                } else {
                    let group = if is_valid_request_id(&request_id) && caller_alive(window, &request_id)? {
                        let (result, completed) = mpsc::channel();
                        let canceled = Arc::new(AtomicBool::new(false));
                        spawn_completion_bridge(request_id.clone(), completed, events.clone(), None);
                        pending.insert(
                            request_id.clone(),
                            PendingLaunch {
                                dispatched: false,
                                stream: None,
                                completed: None,
                                canceled: Some(canceled.clone()),
                            },
                        );
                        let group_index = completions.len();
                        completions.push(RestoredCompletion {
                            request_id: request_id.clone(),
                            result,
                            canceled,
                            initial_ok: !failed_set.contains(request_id.as_str()),
                        });
                        Some(group_index)
                    } else {
                        let _ = fs::remove_file(caller_lock_path(window, &request_id));
                        None
                    };
                    request_groups.insert(request_id, group.clone());
                    group
                };
                if entry.is_none() {
                    continue;
                }
                entry
            }
            None => None,
        };
        if index == stored.active {
            new_active = restored_tabs.len();
        }
        restored_tabs.push(RestoredTab {
            document: tab.document.into_document(),
            required_output: tab.required_output.map(PathBuf::from),
            completion_group,
        });
    }
    if restored_tabs.is_empty() {
        return Ok(true);
    }
    let _ = incoming.send(LaunchEvent::Handoff(HandoffState {
        tabs: restored_tabs,
        active: new_active,
        completions,
    }));
    Ok(false)
}


#[cfg(test)]
mod tests {
    use super::*;

    struct TestDirectory(PathBuf);

    impl TestDirectory {
        fn new() -> Self {
            let path = std::env::temp_dir().join(unique_name("kd4"));
            private_dir(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TestDirectory {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn merge_request(output: &str) -> Invocation {
        let document = LaunchFiles::new(OpenDocument::Open(OpenFiles {
            a: "test_data/merge/whitespace_rs/base.rs".into(),
            b: "test_data/merge/whitespace_rs/left.rs".into(),
            c: Some("test_data/merge/whitespace_rs/right.rs".into()),
            output: Some(output.into()),
            labels: Labels {
                a: Some("Base".into()),
                b: Some("Local".into()),
                c: Some("Remote".into()),
            },
            allow_missing: Vec::new(),
        }))
        .unwrap();
        Invocation { document, dispatched: false }
    }

    #[test]
    fn invocations_preserve_labels_and_resolve_paths_in_the_launcher() {
        let output = "result folder/merge.txt";
        let json = serde_json::to_vec(&merge_request(output)).unwrap();
        let decoded: Invocation = serde_json::from_slice(&json).unwrap();
        let OpenDocument::Open(files) = decoded.document.document() else { panic!("expected merge request") };
        assert_eq!(files.output, Some(std::path::absolute(output).unwrap()));
        assert_eq!(files.labels.c.as_deref(), Some("Remote"));
        assert!(files.a.is_absolute() && files.b.is_absolute() && files.c.unwrap().is_absolute());
    }

    #[test]
    fn a_request_to_restore_the_tabs_or_show_the_open_dialog_survives_the_handoff() {
        for document in [OpenDocument::Restore { force: false }, OpenDocument::Restore { force: true }, OpenDocument::OpenDialog] {
            let request = LaunchFiles::new(document.clone()).unwrap();
            let decoded: LaunchFiles = serde_json::from_slice(&serde_json::to_vec(&request).unwrap()).unwrap();
            assert_eq!(decoded.document(), document);
        }
    }

    #[test]
    fn batch_launches_resolve_paths_and_preserve_missing_side_flags() {
        let batch = vec![
            OpenFiles { a: "first/a.rs".into(), b: "first/b.rs".into(), ..OpenFiles::default() },
            OpenFiles {
                a: "second/a.rs".into(),
                b: "second/b.rs".into(),
                labels: Labels { a: Some("Missing".into()), b: None, c: None },
                allow_missing: vec![Document::A],
                ..OpenFiles::default()
            },
        ];
        let request = LaunchFiles::new(OpenDocument::OpenMany(batch)).unwrap();
        let decoded: LaunchFiles = serde_json::from_slice(&serde_json::to_vec(&request).unwrap()).unwrap();
        let OpenDocument::OpenMany(files) = decoded.document() else { panic!("expected batch launch") };
        assert_eq!(files.len(), 2);
        assert!(files.iter().all(|item| item.a.is_absolute() && item.b.is_absolute()));
        assert_eq!(files[1].allow_missing, [Document::A]);
        assert_eq!(files[1].labels.a.as_deref(), Some("Missing"));
    }

    #[cfg(unix)]
    #[test]
    fn a_path_with_non_unicode_bytes_survives_the_handoff() {
        use std::os::unix::ffi::OsStringExt;

        let path = PathBuf::from(OsString::from_vec(vec![b'/', b'a', 255]));
        let request = LaunchFiles::new(OpenDocument::Prefill(vec![(Document::A, path.clone())], Labels::default())).unwrap();
        let decoded: LaunchFiles = serde_json::from_slice(&serde_json::to_vec(&request).unwrap()).unwrap();
        assert_eq!(decoded.document(), OpenDocument::Prefill(vec![(Document::A, path)], Labels::default()));
    }

    fn start_server(window: &Path) -> (Server, mpsc::Receiver<LaunchEvent>, Waker) {
        match Server::start(window.to_path_buf()).unwrap() {
            ServerStart::Started { server, incoming, waker } => (server, incoming, waker),
            ServerStart::AllCanceled => panic!("expected server to start"),
        }
    }

    fn expect_request(event: LaunchEvent) -> OpenRequest {
        match event {
            LaunchEvent::Request(request) => request,
            LaunchEvent::Handoff(_) => panic!("expected OpenRequest, got Handoff"),
        }
    }

    #[test]
    fn running_window_receives_both_launches_and_reports_their_results_independently() {
        let root = TestDirectory::new();
        let name = unique_name("window");
        let window = root.0.join(&name);
        private_dir(&window).unwrap();
        let (server, incoming, _) = start_server(&window);
        fs::write(root.0.join("current"), name).unwrap();
        assert_eq!(current_window(&root.0).unwrap(), Some(window.clone()));

        let first = PendingRequest::submit_live(&window, &serde_json::to_vec(&merge_request("first.txt")).unwrap(), true).unwrap();
        let second = PendingRequest::submit_live(&window, &serde_json::to_vec(&merge_request("second.txt")).unwrap(), true).unwrap();
        for _ in 0..2 {
            let OpenRequest { document, completion } = expect_request(incoming.recv_timeout(Duration::from_secs(5)).unwrap());
            let OpenDocument::Open(files) = document else { panic!("expected merge request") };
            let OpenCompletion::TabClosed { result, .. } = completion else { panic!("expected a tab result") };
            result.send(files.output.unwrap().ends_with("second.txt")).unwrap();
        }
        drop(server);

        assert_eq!(first.wait(&window).unwrap(), Some(false));
        assert_eq!(second.wait(&window).unwrap(), Some(true));
        assert_eq!(current_window(&root.0).unwrap(), None);
    }

    #[test]
    fn startup_request_is_ready_before_the_gui_draws() {
        let window = TestDirectory::new();
        let launch = merge_request("first.txt");
        let pending = PendingRequest::publish_startup(&window.0, &serde_json::to_vec(&launch).unwrap(), true).unwrap();
        let (server, incoming, _) = start_server(&window.0);
        let request = expect_request(incoming.try_recv().unwrap());
        assert_eq!(request.document, launch.document.document());
        let OpenCompletion::TabClosed { result, .. } = request.completion else { panic!("expected TabClosed") };
        result.send(true).unwrap();
        assert_eq!(pending.wait(&window.0).unwrap(), Some(true));
        drop(server);
    }

    #[test]
    fn dispatched_launch_request_is_acknowledged_without_waiting_for_the_tab_to_close() {
        let window = TestDirectory::new();
        let (server, incoming, _) = start_server(&window.0);
        let launch = Invocation {
            document: LaunchFiles::new(OpenDocument::OpenDialog).unwrap(),
            dispatched: true,
        };
        let pending = PendingRequest::submit_live(&window.0, &serde_json::to_vec(&launch).unwrap(), false).unwrap();
        let request = expect_request(incoming.recv_timeout(Duration::from_secs(5)).unwrap());
        assert_eq!(request.document, OpenDocument::OpenDialog);
        let OpenCompletion::Dispatched { result } = request.completion else { panic!("expected a dispatch result") };
        result.send(true).unwrap();
        drop(server);
        assert_eq!(pending.wait(&window.0).unwrap(), Some(true));
    }

    #[test]
    fn a_request_left_unclaimed_by_a_closed_window_can_be_retried() {
        let window = TestDirectory::new();
        let launch = merge_request("unclaimed.txt");
        let pending = PendingRequest::publish_startup(&window.0, &serde_json::to_vec(&launch).unwrap(), true).unwrap();
        assert_eq!(pending.wait(&window.0).unwrap(), None);
    }

    #[test]
    fn losing_a_waiting_caller_cancels_its_tab_and_wakes_the_window() {
        let window = TestDirectory::new();
        let (server, incoming, waker) = start_server(&window.0);
        let woke = Arc::new(AtomicBool::new(false));
        let woke_flag = woke.clone();
        let _ = waker.set(Box::new(move || woke_flag.store(true, Ordering::Release)));
        let pending = PendingRequest::submit_live(&window.0, &serde_json::to_vec(&merge_request("canceled.txt")).unwrap(), true).unwrap();
        let request_id = pending.request_id.clone();
        let OpenRequest { completion, .. } = expect_request(incoming.recv_timeout(Duration::from_secs(5)).unwrap());
        let OpenCompletion::TabClosed { result: _result, canceled, .. } = completion else { panic!("expected a tab result") };
        assert!(!canceled.load(Ordering::Acquire));
        let initial_wake_deadline = Instant::now() + Duration::from_secs(5);
        while !woke.load(Ordering::Acquire) {
            assert!(Instant::now() < initial_wake_deadline, "server did not wake the window for the incoming request");
            thread::sleep(Duration::from_millis(5));
        }
        woke.store(false, Ordering::Release);

        // Simulate the launcher terminating abruptly: the OS closes its socket and releases its handles.
        let started = Instant::now();
        drop(pending);
        let deadline = Instant::now() + Duration::from_secs(5);
        while !canceled.load(Ordering::Acquire) || !woke.load(Ordering::Acquire) {
            assert!(Instant::now() < deadline, "server did not cancel the tab and wake the window after the caller disconnected");
            thread::sleep(Duration::from_millis(2));
        }
        assert!(started.elapsed() < Duration::from_secs(1), "socket EOF cancellation should be event-driven");
        assert!(!caller_lock_path(&window.0, &request_id).exists());
        drop(server);
    }

    #[test]
    fn an_abandoned_unclaimed_request_is_discarded_without_opening_a_tab() {
        let window = TestDirectory::new();
        let mut pending = PendingRequest::publish_startup(&window.0, &serde_json::to_vec(&merge_request("abandoned.txt")).unwrap(), true).unwrap();
        let caller_path = caller_lock_path(&window.0, &pending.request_id);
        drop(pending.caller.take());
        let (_server, incoming, _) = start_server(&window.0);
        assert!(incoming.try_recv().is_err());
        assert!(!window.0.join(STARTUP).exists());
        assert!(!caller_path.exists());
    }

    #[test]
    fn a_failed_accept_does_not_end_listening() {
        let listener = TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0))).unwrap();
        let _client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let stopping = AtomicBool::new(false);
        let (events, received) = mpsc::channel();
        let mut calls = 0;
        accept_connections(
            || {
                calls += 1;
                match calls {
                    1 => Err(io::Error::from(ErrorKind::ConnectionReset)),
                    2 => listener.accept().map(|(stream, _)| IpcStream::Tcp(stream)),
                    _ => {
                        stopping.store(true, Ordering::Release);
                        Err(io::Error::from(ErrorKind::ConnectionAborted))
                    }
                }
            },
            &stopping,
            &events,
        );
        assert_eq!(calls, 3);
        assert!(matches!(received.try_recv(), Ok(ServerEvent::Connection(_))));
        assert!(received.try_recv().is_err());
    }

    #[test]
    fn listening_ends_when_accept_keeps_failing() {
        let (events, _received) = mpsc::channel();
        let mut calls = 0;
        accept_connections(
            || {
                calls += 1;
                Err(io::Error::from(ErrorKind::ConnectionReset))
            },
            &AtomicBool::new(false),
            &events,
        );
        assert_eq!(calls, MAX_ACCEPT_FAILURES);
    }

    #[test]
    fn tcp_endpoint_rejects_wrong_authentication_token() {
        let window = TestDirectory::new();
        let listener = TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0))).unwrap();
        let port = listener.local_addr().unwrap().port();
        let expected_token = random_token();
        let wrong_token = "00000000000000000000000000000000";
        assert_ne!(expected_token, wrong_token);
        let server_token = expected_token.clone();
        let server_thread = thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut ipc = IpcStream::Tcp(stream);
            read_wire_request(&mut ipc, Some(&server_token))
        });
        let wrong_info = EndpointInfo {
            generation: "g".to_string(),
            kind: EndpointKind::Tcp {
                port,
                token: wrong_token.to_string(),
            },
        };
        let mut client = IpcStream::connect(&wrong_info).unwrap();
        let _ = write_json_line(&mut client, &WireRequest::Shutdown);
        let error = server_thread.join().unwrap().unwrap_err();
        assert_eq!(error.kind(), ErrorKind::PermissionDenied);
        let _ = window;
    }

    #[test]
    fn update_handoff_transfers_live_lock_reopens_merge_and_app_tabs_and_keeps_waiter_alive() {
        let window = TestDirectory::new();
        let (mut server1, incoming1, _) = start_server(&window.0);

        let pending = PendingRequest::submit_live(&window.0, &serde_json::to_vec(&merge_request("handoff-out.txt")).unwrap(), true).unwrap();
        let OpenRequest { document, completion } = expect_request(incoming1.recv_timeout(Duration::from_secs(5)).unwrap());
        let OpenDocument::Open(cli_files) = document else { panic!("expected merge request") };
        let OpenCompletion::TabClosed { request_id, result: cli_tx, .. } = completion else { panic!("expected TabClosed") };

        // Start a real waiter thread blocking on the IPC socket across the entire double-lock handoff.
        let waiter_window = window.0.clone();
        let waiter = thread::spawn(move || pending.wait(&waiter_window));

        let app_files = OpenFiles {
            a: PathBuf::from("app-a.txt"),
            b: PathBuf::from("app-b.txt"),
            c: Some(PathBuf::from("app-c.txt")),
            output: Some(PathBuf::from("app-out.txt")),
            labels: Labels::default(),
            allow_missing: Vec::new(),
        };
        let stored = StoredHandoff {
            tabs: vec![
                StoredHandoffTab {
                    document: StoredHandoffDocument::Open(LaunchOpenFiles::from_open_files(app_files.clone())),
                    required_output: Some(OsString::from("app-out.txt")),
                    request_id: None,
                },
                StoredHandoffTab {
                    document: StoredHandoffDocument::Open(LaunchOpenFiles::from_open_files(cli_files.clone())),
                    required_output: cli_files.output.clone().map(PathBuf::into_os_string),
                    request_id: Some(request_id.clone()),
                },
            ],
            active: 1,
            failed_requests: Vec::new(),
        };
        let (live_lock, _) = server1.prepare_handoff(&stored).unwrap();

        // Start server2 on another thread: it acquires `live-handoff` and waits on `live`.
        let server2_window = window.0.clone();
        let server2_thread = thread::spawn(move || start_server(&server2_window));
        let deadline = Instant::now() + Duration::from_secs(5);
        while !file_locked(&window.0.join(LIVE_HANDOFF)).unwrap() {
            assert!(Instant::now() < deadline, "server2 did not acquire live-handoff");
            thread::sleep(Duration::from_millis(5));
        }
        // Window stays live continuously while server1 drops `live` and server2 takes over.
        assert!(live(&window.0).unwrap());
        drop(live_lock);
        drop(cli_tx);

        let (server2, incoming2, _) = server2_thread.join().unwrap();
        assert!(live(&window.0).unwrap());
        assert!(!window.0.join(HANDOFF).exists());
        let LaunchEvent::Handoff(state) = incoming2.try_recv().unwrap() else { panic!("expected Handoff event") };
        assert_eq!(state.active, 1);
        assert_eq!(state.tabs.len(), 2);
        assert_eq!(state.tabs[0].document, HandoffDocument::Open(app_files));
        assert_eq!(state.tabs[0].completion_group, None);
        assert_eq!(state.tabs[1].document, HandoffDocument::Open(cli_files));
        assert_eq!(state.tabs[1].completion_group, Some(0));
        assert_eq!(state.completions.len(), 1);
        assert_eq!(state.completions[0].request_id, request_id);
        assert!(state.completions[0].initial_ok);

        // Complete the re-attached merge tab in server2 and confirm the waiting launcher receives success.
        state.completions[0].result.send(true).unwrap();
        assert_eq!(waiter.join().unwrap().unwrap(), Some(true));
        drop(server2);
    }

    #[test]
    fn update_handoff_skips_dead_cli_caller_and_reports_all_canceled_when_none_survive() {
        let window = TestDirectory::new();
        let request_id = unique_name("open");
        let caller_path = caller_lock_path(&window.0, &request_id);
        let caller = lock_file(&caller_path).unwrap();
        caller.lock().unwrap();
        drop(caller);

        let stored = StoredHandoff {
            tabs: vec![StoredHandoffTab {
                document: StoredHandoffDocument::Open(LaunchOpenFiles::from_open_files(OpenFiles {
                    a: "a".into(),
                    b: "b".into(),
                    ..OpenFiles::default()
                })),
                required_output: None,
                request_id: Some(request_id),
            }],
            active: 0,
            failed_requests: Vec::new(),
        };
        fs::write(window.0.join(HANDOFF), serde_json::to_vec(&stored).unwrap()).unwrap();
        assert!(matches!(Server::start(window.0.clone()).unwrap(), ServerStart::AllCanceled));
        assert!(!caller_path.exists());
    }

    #[test]
    fn update_handoff_with_no_tabs_requests_the_open_dialog() {
        let window = TestDirectory::new();
        let stored = StoredHandoff {
            tabs: Vec::new(),
            active: 0,
            failed_requests: Vec::new(),
        };
        fs::write(window.0.join(HANDOFF), serde_json::to_vec(&stored).unwrap()).unwrap();
        let (_server, incoming, _) = start_server(&window.0);
        let request = expect_request(incoming.try_recv().unwrap());
        assert_eq!(request.document, OpenDocument::OpenDialog);
    }

    #[test]
    fn update_handoff_reattaches_and_handles_post_restart_cancellation_over_ipc() {
        let window = TestDirectory::new();
        let live_id = unique_name("open");
        let caller_path = caller_lock_path(&window.0, &live_id);
        let caller = lock_file(&caller_path).unwrap();
        caller.lock().unwrap();

        let unread = PendingRequest::publish_startup(&window.0, &serde_json::to_vec(&merge_request("unread.txt")).unwrap(), true).unwrap();
        let stored = StoredHandoff {
            tabs: vec![StoredHandoffTab {
                document: StoredHandoffDocument::Open(LaunchOpenFiles::from_open_files(OpenFiles {
                    a: "a".into(),
                    b: "b".into(),
                    ..OpenFiles::default()
                })),
                required_output: Some(OsString::from("live.txt")),
                request_id: Some(live_id.clone()),
            }],
            active: 0,
            failed_requests: Vec::new(),
        };
        fs::write(window.0.join(HANDOFF), serde_json::to_vec(&stored).unwrap()).unwrap();
        let (server, incoming, waker) = start_server(&window.0);
        let woke = Arc::new(AtomicBool::new(false));
        let woke_flag = woke.clone();
        let _ = waker.set(Box::new(move || woke_flag.store(true, Ordering::Release)));

        let LaunchEvent::Handoff(state) = incoming.try_recv().unwrap() else { panic!("expected Handoff") };
        let OpenRequest { completion: unread_completion, .. } = expect_request(incoming.try_recv().unwrap());
        let OpenCompletion::TabClosed { result: unread_tx, .. } = unread_completion else { panic!("expected unread TabClosed") };
        unread_tx.send(true).unwrap();

        // Client re-attaches over IPC after restart, then disconnects (simulating Ctrl+C).
        let (mut attached_stream, _) = connect_live_endpoint(&window.0, None).unwrap().unwrap();
        write_json_line(&mut attached_stream, &WireRequest::Attach { request_id: live_id.clone() }).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        let canceled = state.completions[0].canceled.clone();
        assert!(!canceled.load(Ordering::Acquire));

        drop(attached_stream);
        drop(caller);
        while !canceled.load(Ordering::Acquire) || !woke.load(Ordering::Acquire) {
            assert!(Instant::now() < deadline, "restarted server did not cancel the re-attached tab");
            thread::sleep(Duration::from_millis(5));
        }
        assert!(!caller_path.exists());
        assert_eq!(unread.wait(&window.0).unwrap(), Some(true));
        drop(server);
    }


    #[test]
    fn local_server_queues_request_without_startup_file_and_accepts_second_ipc_client() {
        let root = TestDirectory::new();
        let name = unique_name("window");
        let window = root.0.join(&name);
        private_dir(&window).unwrap();
        let first_id = unique_name("open");
        let first_doc = merge_request("local-first.txt").document.document();
        let LocalServer { server, incoming, waker: _, local_result, request } =
            Server::start_local(window.clone(), first_id.clone(), first_doc.clone(), false, true).unwrap();
        fs::write(root.0.join("current"), &name).unwrap();

        assert!(!window.join(STARTUP).exists());
        assert!(caller_alive(&window, &first_id).unwrap());
        assert_eq!(current_window(&root.0).unwrap(), Some(window.clone()));

        let first = expect_request(incoming.try_recv().unwrap());
        assert_eq!(first.document, first_doc);
        let OpenCompletion::TabClosed { request_id: got_id, result: first_tx, .. } = first.completion else {
            panic!("expected TabClosed for local request");
        };
        assert_eq!(got_id, first_id);

        let second = PendingRequest::submit_live(&window, &serde_json::to_vec(&merge_request("ipc-second.txt")).unwrap(), true).unwrap();
        let second_req = expect_request(incoming.recv_timeout(Duration::from_secs(5)).unwrap());
        let OpenCompletion::TabClosed { result: second_tx, .. } = second_req.completion else {
            panic!("expected TabClosed for IPC request");
        };
        first_tx.send(true).unwrap();
        second_tx.send(false).unwrap();

        drop(server);
        assert_eq!(local_result.recv().unwrap(), true);
        drop(request);
        assert_eq!(second.wait(&window).unwrap(), Some(false));
        assert_eq!(current_window(&root.0).unwrap(), None);
    }


    #[test]
    fn local_server_update_handoff_preserves_local_waiter_for_reattachment() {
        let window = TestDirectory::new();
        let request_id = unique_name("open");
        let doc = merge_request("local-handoff.txt").document.document();
        let LocalServer { mut server, incoming: incoming1, waker: _, local_result: _, request } =
            Server::start_local(window.0.clone(), request_id.clone(), doc.clone(), false, true).unwrap();
        assert!(!window.0.join(STARTUP).exists());

        let OpenRequest { document, completion } = expect_request(incoming1.try_recv().unwrap());
        let OpenDocument::Open(cli_files) = document else { panic!("expected merge request") };
        let OpenCompletion::TabClosed { request_id: got_id, result: cli_tx, .. } = completion else {
            panic!("expected TabClosed");
        };
        assert_eq!(got_id, request_id);

        let stored = StoredHandoff {
            tabs: vec![StoredHandoffTab {
                document: StoredHandoffDocument::Open(LaunchOpenFiles::from_open_files(cli_files.clone())),
                required_output: cli_files.output.clone().map(PathBuf::into_os_string),
                request_id: Some(request_id.clone()),
            }],
            active: 0,
            failed_requests: Vec::new(),
        };
        let (live_lock, kept_ids) = server.prepare_handoff(&stored).unwrap();
        assert_eq!(kept_ids, vec![request_id.clone()]);
        assert!(caller_alive(&window.0, &request_id).unwrap());

        let server2_window = window.0.clone();
        let server2_thread = thread::spawn(move || start_server(&server2_window));
        let deadline = Instant::now() + Duration::from_secs(5);
        while !file_locked(&window.0.join(LIVE_HANDOFF)).unwrap() {
            assert!(Instant::now() < deadline, "server2 did not acquire live-handoff");
            thread::sleep(Duration::from_millis(5));
        }
        assert!(live(&window.0).unwrap());
        drop(live_lock);
        drop(cli_tx);

        let (server2, incoming2, _) = server2_thread.join().unwrap();
        let LaunchEvent::Handoff(state) = incoming2.try_recv().unwrap() else { panic!("expected Handoff event") };
        assert_eq!(state.completions.len(), 1);
        assert_eq!(state.completions[0].request_id, request_id);

        let waiter_window = window.0.clone();
        let waiter = thread::spawn(move || request.wait(&waiter_window));
        state.completions[0].result.send(true).unwrap();
        assert_eq!(waiter.join().unwrap().unwrap(), Some(true));
        drop(server2);
    }


    #[cfg(unix)]
    #[test]
    fn unix_socket_endpoint_delivers_requests_and_cancels_on_eof() {
        let dir = PathBuf::from(format!("/tmp/kd4-sock-{}", process::id()));
        let _ = fs::remove_dir_all(&dir);
        private_dir(&dir).unwrap();
        let (server, incoming, _) = start_server(&dir);
        let endpoint = read_endpoint(&dir).unwrap().unwrap();
        assert!(matches!(endpoint.kind, EndpointKind::Unix(_)), "expected Unix domain socket in short dir");

        let pending = PendingRequest::submit_live(&dir, &serde_json::to_vec(&merge_request("unix.txt")).unwrap(), true).unwrap();
        let OpenRequest { completion, .. } = expect_request(incoming.recv_timeout(Duration::from_secs(5)).unwrap());
        let OpenCompletion::TabClosed { result, .. } = completion else { panic!("expected TabClosed") };
        result.send(true).unwrap();
        assert_eq!(pending.wait(&dir).unwrap(), Some(true));
        drop(server);
        let _ = fs::remove_dir_all(&dir);
    }
}
