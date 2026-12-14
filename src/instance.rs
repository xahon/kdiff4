use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::fs::{self, File, TryLockError};
use std::io::{self, ErrorKind};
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
const POLL_INTERVAL: Duration = Duration::from_millis(50);
const HANDOFF_POLL_INTERVAL: Duration = Duration::from_millis(10);
const START_TIMEOUT: Duration = Duration::from_secs(15);
const LIVE: &str = "live";
const LIVE_HANDOFF: &str = "live-handoff";
const HANDOFF: &str = "handoff.json";
const REQUEST: &str = "request.json";
const CLAIMED: &str = "claimed.json";
const RESULT: &str = "result";
const CALLER: &str = "caller";

type Waker = Arc<OnceLock<Box<dyn Fn() + Send + Sync>>>;


#[derive(Debug, Serialize, Deserialize)]
struct Invocation {
    document: LaunchFiles,
    /// True when the launcher exits as soon as the window accepts the request, instead of waiting for a tab to close.
    #[serde(default)]
    dispatched: bool,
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
        let tabs = restart.tabs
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
        Self { tabs, active: restart.active, failed_requests: restart.failed_requests.clone() }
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


/// Keeps election and request publication in order. The window holds its own liveness lock.
pub fn launch(launch: OpenDocument) -> anyhow::Result<bool> {
    submit(launch, false)
}


/// Starts or activates the main window and shows the Open dialog in front of it.
pub fn open_dialog() -> anyhow::Result<bool> {
    submit(OpenDocument::OpenDialog, true)
}


/// Asks the window, starting it if there is none, to reopen saved tabs. False when the setting is off (unless `force` is set) or none were opened.
pub fn restore_tabs(force: bool) -> anyhow::Result<bool> {
    submit(OpenDocument::Restore { force }, true)
}


pub fn has_window() -> io::Result<bool> {
    let Some(cache) = dirs::cache_dir() else {
        return Ok(false);
    };
    current_window(&cache.join("kdiff4").join("instance-v2")).map(|window| window.is_some())
}


fn submit(launch: OpenDocument, dispatched: bool) -> anyhow::Result<bool> {
    let document = LaunchFiles::new(launch).context("cannot resolve launch paths")?;
    let watch_caller = !dispatched;
    let request = Invocation { document, dispatched };
    let json = serde_json::to_vec(&request).context("cannot encode launch request")?;
    let cache = dirs::cache_dir().context("no per-user cache directory for the running window")?;
    let root = cache.join("kdiff4").join("instance-v2");
    private_dir(&root).context("cannot create the window directory")?;
    for _ in 0..2 {
        let gate = lock_file(&root.join("election")).context("cannot open the window election lock")?;
        gate.lock().context("cannot acquire the window election lock")?;
        let (window, pending, guard) = match current_window(&root).context("cannot find the running window")? {
            Some(window) => match PendingRequest::publish(&window, &json, watch_caller) {
                Ok(pending) => (window, pending, None),
                Err(error) if error.kind() == ErrorKind::NotFound && !live(&window)? => continue,
                Err(error) => return Err(error).context("cannot send files to the window"),
            },
            None => {
                let (window, pending, guard) = start_window(&root, &json, watch_caller).context("cannot start the Kdiff4 window")?;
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
    File::options().read(true).write(true).create(true).truncate(false).open(path)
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


fn caller_alive(request: &Path) -> io::Result<bool> {
    let lock = match File::options().read(true).write(true).open(request.join(CALLER)) {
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
    fs::create_dir(&window)?;
    let started: anyhow::Result<_> = (|| {
        let pending = PendingRequest::publish(&window, json, watch_caller)?;
        let mut command = process::Command::new(std::env::current_exe()?);
        command.env(SERVER_ENV, &window).env_remove(RESTORE_TABS_ENV).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
        detach_child(&mut command);
        let mut guard = interrupt::ChildGuard::new(command.spawn()?);
        await_window(&window, guard.child_mut())?;
        fs::write(root.join("current"), name)?;
        Ok((pending, guard))
    })();
    if started.is_err() {
        let _ = fs::remove_file(window.join(LIVE));
        let _ = fs::remove_dir(&window);
    }
    let (pending, guard) = started?;
    Ok((window, pending, guard))
}


fn await_window(window: &Path, child: &mut Child) -> anyhow::Result<()> {
    let start = Instant::now();
    while !live(window)? {
        if let Some(status) = child.try_wait()? {
            anyhow::bail!("the window process exited during startup ({status})");
        }
        anyhow::ensure!(start.elapsed() < START_TIMEOUT, "the window process did not start in time");
        thread::sleep(POLL_INTERVAL);
    }
    Ok(())
}


struct PendingRequest {
    path: PathBuf,
    caller: Option<File>,
}


impl PendingRequest {
    fn publish(window: &Path, json: &[u8], watch_caller: bool) -> io::Result<Self> {
        let path = window.join(unique_name("open"));
        fs::create_dir(&path)?;
        let mut pending = Self { path, caller: None };
        if watch_caller {
            let caller = lock_file(&pending.path.join(CALLER))?;
            caller.lock()?;
            pending.caller = Some(caller);
        }
        fs::write(pending.path.join("writing"), json)?;
        fs::rename(pending.path.join("writing"), pending.path.join(REQUEST))?;
        Ok(pending)
    }

    fn result(&self) -> io::Result<Option<bool>> {
        match fs::read(self.path.join(RESULT)) {
            Ok(bytes) => match bytes.as_slice() {
                b"1" => Ok(Some(true)),
                b"0" => Ok(Some(false)),
                _ => Err(io::Error::new(ErrorKind::InvalidData, "invalid tab result")),
            },
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }

    fn wait(&self, window: &Path) -> io::Result<Option<bool>> {
        loop {
            if let Some(success) = self.result()? {
                return Ok(Some(success));
            }
            if !live(window)? {
                return match self.result()? {
                    Some(success) => Ok(Some(success)),
                    None if self.path.join(REQUEST).try_exists()? => Ok(None),
                    None => Err(io::Error::other("the window stopped before the tab finished")),
                };
            }
            if !self.path.join(REQUEST).try_exists()?
                && !self.path.join(CLAIMED).try_exists()?
                && !self.path.join(REQUEST).try_exists()?
            {
                return self.result()?.map(Some).ok_or_else(|| io::Error::other("the tab result was lost"));
            }
            thread::sleep(POLL_INTERVAL);
        }
    }
}


fn remove_request_files(path: &Path) {
    for name in ["writing", REQUEST, CLAIMED, RESULT, CALLER] {
        let _ = fs::remove_file(path.join(name));
    }
    let _ = fs::remove_dir(path);
}


impl Drop for PendingRequest {
    fn drop(&mut self) {
        drop(self.caller.take());
        remove_request_files(&self.path);
        if let Some(window) = self.path.parent() {
            let _ = fs::remove_dir(window);
        }
    }
}


struct PendingLaunch {
    request_id: String,
    path: PathBuf,
    completion: mpsc::Receiver<bool>,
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


/// Watches the launch inbox and writes per-tab results off the UI thread.
pub struct Server {
    window: PathBuf,
    stop: mpsc::Sender<bool>,
    worker: Option<JoinHandle<Option<(File, Vec<PendingLaunch>)>>>,
}


impl Server {
    pub fn start(window: PathBuf) -> io::Result<ServerStart> {
        let (stop, stopped) = mpsc::channel();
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
        // Startup requests and update handoffs are read before the GUI draws.
        let mut pending = Vec::new();
        let all_canceled = match handoff {
            Some(Ok(stored)) => apply_handoff(&window, stored, &incoming, &mut pending)?,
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
        let new_requests = read_requests(&window, &incoming, &wake, &mut pending)?;
        if all_canceled && new_requests == 0 {
            drop(lock);
            let _ = fs::remove_file(window.join(LIVE));
            let _ = fs::remove_file(window.join(LIVE_HANDOFF));
            let _ = fs::remove_dir(&window);
            return Ok(ServerStart::AllCanceled);
        }
        let worker_window = window.clone();
        let worker = thread::Builder::new().name("kdiff4-launches".to_string()).spawn(move || {
            let mut handoff = false;
            loop {
                if let Err(error) = read_requests(&worker_window, &incoming, &wake, &mut pending) {
                    log::error!("cannot read launch requests: {error}");
                }
                write_results(&mut pending, &wake);
                match stopped.recv_timeout(POLL_INTERVAL) {
                    Ok(is_handoff) => {
                        handoff = is_handoff;
                        break;
                    }
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                }
            }
            if handoff {
                return Some((lock, pending));
            }
            write_results(&mut pending, &wake);
            drop(lock);
            let _ = fs::remove_file(worker_window.join(LIVE));
            let _ = fs::remove_file(worker_window.join(LIVE_HANDOFF));
            let _ = fs::remove_file(worker_window.join(HANDOFF));
            let _ = fs::remove_dir(worker_window);
            None
        })?;
        Ok(ServerStart::Started {
            server: Self { window, stop, worker: Some(worker) },
            incoming: requests,
            waker,
        })
    }

    /// Hands this window directory, its open tabs and any waiting CLI launchers over to the updated executable with no gap in window liveness.
    pub fn hand_off(mut self, restart: RestartRequest) -> anyhow::Result<()> {
        let _ = self.stop.send(true);
        let Some(worker) = self.worker.take() else {
            anyhow::bail!("launch worker already stopped");
        };
        let Some((lock, pending)) = worker.join().map_err(|_| anyhow::anyhow!("launch worker panicked"))? else {
            anyhow::bail!("launch worker exited before update handoff");
        };
        let handed_off_ids: HashSet<&str> = restart.tabs
            .iter()
            .filter_map(|tab| tab.request_id.as_deref())
            .collect();
        let mut kept_pending = Vec::new();
        for launch in pending {
            if handed_off_ids.contains(launch.request_id.as_str()) {
                kept_pending.push(launch);
                continue;
            }
            match launch.completion.try_recv() {
                Ok(success) => write_tab_result(&launch.path, success),
                Err(mpsc::TryRecvError::Empty) => {
                    if launch.path.join(CLAIMED).try_exists().unwrap_or(false) {
                        if launch.canceled.is_some() && matches!(caller_alive(&launch.path), Ok(false)) {
                            remove_request_files(&launch.path);
                        } else if fs::rename(launch.path.join(CLAIMED), launch.path.join(REQUEST)).is_ok() {
                            kept_pending.push(launch);
                        } else {
                            write_tab_result(&launch.path, false);
                        }
                    }
                }
                Err(mpsc::TryRecvError::Disconnected) => write_tab_result(&launch.path, false),
            }
        }
        let stored = StoredHandoff::from_restart(&restart);
        let handed_off: anyhow::Result<()> = (|| {
            let json = serde_json::to_vec(&stored).context("cannot encode update handoff state")?;
            let writing = self.window.join("handoff.writing");
            fs::write(&writing, json).context("cannot write update handoff state")?;
            fs::rename(&writing, self.window.join(HANDOFF)).context("cannot publish update handoff state")?;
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
            for launch in &kept_pending {
                if !launch.path.join(RESULT).exists() {
                    write_tab_result(&launch.path, false);
                }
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
        let _ = self.stop.send(false);
        if let Some(worker) = self.worker.take() && worker.join().is_err() {
            log::error!("launch worker panicked");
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
        thread::sleep(HANDOFF_POLL_INTERVAL);
    }
    Ok(())
}


fn read_handoff(path: &Path) -> anyhow::Result<StoredHandoff> {
    Ok(serde_json::from_slice(&fs::read(path)?)?)
}


/// Re-attaches waiting CLI callers from `stored` and queues `LaunchEvent::Handoff` (or `OpenDialog` when the previous window had no open tabs). Returns `true` when every handed-off tab had a CLI caller that already died.
fn apply_handoff(
    window: &Path,
    stored: StoredHandoff,
    incoming: &mpsc::Sender<LaunchEvent>,
    pending: &mut Vec<PendingLaunch>,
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
                    let group = if is_valid_request_id(&request_id) {
                        let path = window.join(&request_id);
                        if path.join(CLAIMED).try_exists()? && caller_alive(&path)? {
                            let (result, completed) = mpsc::channel();
                            let canceled = Arc::new(AtomicBool::new(false));
                            pending.push(PendingLaunch {
                                request_id: request_id.clone(),
                                path,
                                completion: completed,
                                canceled: Some(canceled.clone()),
                            });
                            let group_index = completions.len();
                            completions.push(RestoredCompletion {
                                request_id: request_id.clone(),
                                result,
                                canceled,
                                initial_ok: !failed_set.contains(request_id.as_str()),
                            });
                            Some(group_index)
                        } else {
                            remove_request_files(&path);
                            None
                        }
                    } else {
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


fn read_requests(
    window: &Path,
    incoming: &mpsc::Sender<LaunchEvent>,
    wake: &Waker,
    pending: &mut Vec<PendingLaunch>,
) -> io::Result<usize> {
    let mut requests = fs::read_dir(window)?.collect::<io::Result<Vec<_>>>()?;
    requests.sort_by_key(|entry| entry.file_name());
    let mut accepted = 0usize;
    for entry in requests {
        let request_id = entry.file_name().to_string_lossy().into_owned();
        if !request_id.starts_with("open-") {
            continue;
        }
        let path = entry.path();
        let claimed = path.join(CLAIMED);
        match fs::rename(path.join(REQUEST), &claimed) {
            Ok(()) => {}
            Err(error) if error.kind() == ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        }
        let (completion, completed) = mpsc::channel();
        let mut canceled = None;
        match read_invocation(&claimed) {
            Ok(Invocation { document, dispatched }) => {
                if !dispatched && !caller_alive(&path)? {
                    remove_request_files(&path);
                    continue;
                }
                let document = document.document();
                log::info!("launch: {document:?}");
                let completion = if dispatched {
                    OpenCompletion::Dispatched { result: completion }
                } else {
                    let flag = Arc::new(AtomicBool::new(false));
                    canceled = Some(flag.clone());
                    OpenCompletion::TabClosed { request_id: request_id.clone(), result: completion, canceled: flag }
                };
                if incoming.send(LaunchEvent::Request(OpenRequest { document, completion })).is_err() {
                    fs::rename(claimed, path.join(REQUEST))?;
                    break;
                }
                accepted += 1;
                if let Some(wake) = wake.get() {
                    wake();
                }
            }
            Err(error) => log::error!("cannot open launch request: {error:#}"),
        }
        pending.push(PendingLaunch { request_id, path, completion: completed, canceled });
    }
    Ok(accepted)
}


fn read_invocation(path: &Path) -> anyhow::Result<Invocation> {
    Ok(serde_json::from_slice(&fs::read(path)?)?)
}


fn write_tab_result(path: &Path, success: bool) {
    let writing = path.join("writing");
    if let Err(error) = fs::write(&writing, if success { b"1" } else { b"0" }).and_then(|()| fs::rename(&writing, path.join(RESULT))) {
        log::error!("cannot write the tab result: {error}");
        let _ = fs::remove_file(path.join(CLAIMED));
    }
}


fn write_results(pending: &mut Vec<PendingLaunch>, wake: &Waker) {
    pending.retain(|launch| {
        let success = match launch.completion.try_recv() {
            Ok(success) => Some(success),
            Err(mpsc::TryRecvError::Disconnected) => Some(false),
            Err(mpsc::TryRecvError::Empty) => None,
        };
        if let Some(success) = success {
            write_tab_result(&launch.path, success);
            return false;
        }
        if let Some(canceled) = &launch.canceled && matches!(caller_alive(&launch.path), Ok(false)) {
            remove_request_files(&launch.path);
            canceled.store(true, Ordering::Release);
            if let Some(wake) = wake.get() {
                wake();
            }
            return false;
        }
        true
    });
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
            labels: Labels { a: Some("Base".into()), b: Some("Local".into()), c: Some("Remote".into()) },
            allow_missing: Vec::new(),
        })).unwrap();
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
        fs::create_dir(&window).unwrap();
        let (server, incoming, _) = start_server(&window);
        fs::write(root.0.join("current"), name).unwrap();
        assert_eq!(current_window(&root.0).unwrap(), Some(window.clone()));

        let first = PendingRequest::publish(&window, &serde_json::to_vec(&merge_request("first.txt")).unwrap(), true).unwrap();
        let second = PendingRequest::publish(&window, &serde_json::to_vec(&merge_request("second.txt")).unwrap(), true).unwrap();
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
        let _pending = PendingRequest::publish(&window.0, &serde_json::to_vec(&launch).unwrap(), true).unwrap();
        let (_server, incoming, _) = start_server(&window.0);
        let request = expect_request(incoming.try_recv().unwrap());
        assert_eq!(request.document, launch.document.document());
        assert!(matches!(request.completion, OpenCompletion::TabClosed { .. }));
    }

    #[test]
    fn dispatched_launch_request_is_acknowledged_without_waiting_for_the_tab_to_close() {
        let window = TestDirectory::new();
        let (server, incoming, _) = start_server(&window.0);
        let launch = Invocation { document: LaunchFiles::new(OpenDocument::OpenDialog).unwrap(), dispatched: true };
        let pending = PendingRequest::publish(&window.0, &serde_json::to_vec(&launch).unwrap(), false).unwrap();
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
        let pending = PendingRequest::publish(&window.0, b"unused", true).unwrap();
        assert_eq!(pending.wait(&window.0).unwrap(), None);
    }

    #[test]
    fn losing_a_waiting_caller_cancels_its_tab_and_wakes_the_window() {
        let window = TestDirectory::new();
        let (server, incoming, waker) = start_server(&window.0);
        let woke = Arc::new(AtomicBool::new(false));
        let woke_flag = woke.clone();
        let _ = waker.set(Box::new(move || woke_flag.store(true, Ordering::Release)));
        let mut pending = PendingRequest::publish(&window.0, &serde_json::to_vec(&merge_request("canceled.txt")).unwrap(), true).unwrap();
        let request_dir = pending.path.clone();
        let OpenRequest { completion, .. } = expect_request(incoming.recv_timeout(Duration::from_secs(5)).unwrap());
        let OpenCompletion::TabClosed { result: _result, canceled, .. } = completion else { panic!("expected a tab result") };
        assert!(!canceled.load(Ordering::Acquire));
        let initial_wake_deadline = Instant::now() + Duration::from_secs(5);
        while !woke.load(Ordering::Acquire) {
            assert!(Instant::now() < initial_wake_deadline, "server did not wake the window for the incoming request");
            thread::sleep(Duration::from_millis(10));
        }
        woke.store(false, Ordering::Release);

        // Wait past a server poll cycle so read_requests runs against the already-claimed directory before the caller dies.
        thread::sleep(POLL_INTERVAL * 2);
        assert!(!canceled.load(Ordering::Acquire));

        // Simulate the launcher terminating abruptly: the OS releases the `caller` lock without touching the request files.
        drop(pending.caller.take());
        let deadline = Instant::now() + Duration::from_secs(5);
        while !canceled.load(Ordering::Acquire) || !woke.load(Ordering::Acquire) {
            assert!(Instant::now() < deadline, "server did not cancel the tab and wake the window after the caller lock dropped");
            thread::sleep(Duration::from_millis(10));
        }
        assert!(!request_dir.exists());
        drop(server);
    }

    #[test]
    fn an_abandoned_unclaimed_request_is_discarded_without_opening_a_tab() {
        let window = TestDirectory::new();
        let mut pending = PendingRequest::publish(&window.0, &serde_json::to_vec(&merge_request("abandoned.txt")).unwrap(), true).unwrap();
        let request_dir = pending.path.clone();
        drop(pending.caller.take());
        let (_server, incoming, _) = start_server(&window.0);
        assert!(incoming.try_recv().is_err());
        assert!(!request_dir.exists());
    }


    #[test]
    fn update_handoff_transfers_live_lock_reopens_merge_and_app_tabs_and_keeps_waiter_alive() {
        let window = TestDirectory::new();
        let (mut server1, incoming1, _) = start_server(&window.0);

        let pending = PendingRequest::publish(&window.0, &serde_json::to_vec(&merge_request("handoff-out.txt")).unwrap(), true).unwrap();
        let OpenRequest { document, completion } = expect_request(incoming1.recv_timeout(Duration::from_secs(5)).unwrap());
        let OpenDocument::Open(cli_files) = document else { panic!("expected merge request") };
        let OpenCompletion::TabClosed { request_id, result: cli_tx, .. } = completion else { panic!("expected TabClosed") };

        // Start a real waiter thread polling PendingRequest::wait across the entire double-lock handoff.
        let waiter_window = window.0.clone();
        let waiter = thread::spawn(move || pending.wait(&waiter_window));

        // Stop server1's worker for handoff while keeping `live` held and `cli_tx` alive.
        let _ = server1.stop.send(true);
        let (live_lock, _pending1) = server1.worker.take().unwrap().join().unwrap().unwrap();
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
        fs::write(window.0.join(HANDOFF), serde_json::to_vec(&stored).unwrap()).unwrap();

        // Start server2 on another thread: it acquires `live-handoff` and waits on `live`.
        let server2_window = window.0.clone();
        let server2_thread = thread::spawn(move || start_server(&server2_window));
        let deadline = Instant::now() + Duration::from_secs(5);
        while !file_locked(&window.0.join(LIVE_HANDOFF)).unwrap() {
            assert!(Instant::now() < deadline, "server2 did not acquire live-handoff");
            thread::sleep(Duration::from_millis(10));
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
        let mut pending = PendingRequest::publish(&window.0, &serde_json::to_vec(&merge_request("dead.txt")).unwrap(), true).unwrap();
        let request_id = pending.path.file_name().unwrap().to_string_lossy().into_owned();
        fs::rename(pending.path.join(REQUEST), pending.path.join(CLAIMED)).unwrap();
        drop(pending.caller.take());

        let stored = StoredHandoff {
            tabs: vec![StoredHandoffTab {
                document: StoredHandoffDocument::Open(LaunchOpenFiles::from_open_files(OpenFiles { a: "a".into(), b: "b".into(), ..OpenFiles::default() })),
                required_output: None,
                request_id: Some(request_id),
            }],
            active: 0,
            failed_requests: Vec::new(),
        };
        fs::write(window.0.join(HANDOFF), serde_json::to_vec(&stored).unwrap()).unwrap();
        assert!(matches!(Server::start(window.0.clone()).unwrap(), ServerStart::AllCanceled));
        assert!(!pending.path.exists());
    }


    #[test]
    fn update_handoff_with_no_tabs_requests_the_open_dialog() {
        let window = TestDirectory::new();
        let stored = StoredHandoff { tabs: Vec::new(), active: 0, failed_requests: Vec::new() };
        fs::write(window.0.join(HANDOFF), serde_json::to_vec(&stored).unwrap()).unwrap();
        let (_server, incoming, _) = start_server(&window.0);
        let request = expect_request(incoming.try_recv().unwrap());
        assert_eq!(request.document, OpenDocument::OpenDialog);
    }


    #[test]
    fn update_handoff_requeues_unread_cli_request_and_handles_post_restart_cancellation() {
        let window = TestDirectory::new();
        let mut live_caller = PendingRequest::publish(&window.0, &serde_json::to_vec(&merge_request("live.txt")).unwrap(), true).unwrap();
        let live_id = live_caller.path.file_name().unwrap().to_string_lossy().into_owned();
        fs::rename(live_caller.path.join(REQUEST), live_caller.path.join(CLAIMED)).unwrap();

        let unread = PendingRequest::publish(&window.0, &serde_json::to_vec(&merge_request("unread.txt")).unwrap(), true).unwrap();
        let stored = StoredHandoff {
            tabs: vec![StoredHandoffTab {
                document: StoredHandoffDocument::Open(LaunchOpenFiles::from_open_files(OpenFiles { a: "a".into(), b: "b".into(), ..OpenFiles::default() })),
                required_output: Some(OsString::from("live.txt")),
                request_id: Some(live_id),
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

        // Drop the re-attached caller lock after restart and verify server2 cancels its tab and cleans up.
        let canceled = state.completions[0].canceled.clone();
        let live_dir = live_caller.path.clone();
        drop(live_caller.caller.take());
        let deadline = Instant::now() + Duration::from_secs(5);
        while !canceled.load(Ordering::Acquire) || !woke.load(Ordering::Acquire) {
            assert!(Instant::now() < deadline, "restarted server did not cancel the re-attached tab");
            thread::sleep(Duration::from_millis(10));
        }
        assert!(!live_dir.exists());
        drop(server);
        assert_eq!(unread.wait(&window.0).unwrap(), Some(true));
    }
}
