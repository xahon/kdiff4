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
use kdiff4_gui::{OpenCompletion, OpenDocument, OpenRequest};
use kdiff4_protocol::{Document, Labels, OpenFiles};
use serde::{Deserialize, Serialize};

use crate::interrupt;

pub const SERVER_ENV: &str = "KDIFF4_WINDOW_DIRECTORY";
pub const RESTORE_TABS_ENV: &str = "KDIFF4_RESTORE_TABS";
const POLL_INTERVAL: Duration = Duration::from_millis(50);
const START_TIMEOUT: Duration = Duration::from_secs(15);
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
    Restore,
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
            OpenDocument::Restore => Ok(Self::Restore),
            OpenDocument::OpenDialog => Ok(Self::OpenDialog),
        }
    }

    fn document(self) -> OpenDocument {
        match self {
            Self::Open(files) => OpenDocument::Open(files.into_open_files()),
            Self::OpenMany(list) => OpenDocument::OpenMany(list.into_iter().map(LaunchOpenFiles::into_open_files).collect()),
            Self::Prefill(paths, labels) => OpenDocument::Prefill(paths.into_iter().map(|(document, path)| (document, path.into())).collect(), labels),
            Self::Restore => OpenDocument::Restore,
            Self::OpenDialog => OpenDocument::OpenDialog,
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


/// Asks the window, starting it if there is none, to open the tabs saved across an update restart. False when it opened none.
pub fn restore_tabs() -> anyhow::Result<bool> {
    submit(OpenDocument::Restore, true)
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


fn live(window: &Path) -> io::Result<bool> {
    let lock = match File::options().read(true).write(true).open(window.join("live")) {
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
        let _ = fs::remove_file(window.join("live"));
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
            if !self.path.join(REQUEST).try_exists()? && !self.path.join(CLAIMED).try_exists()? {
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
    path: PathBuf,
    completion: mpsc::Receiver<bool>,
    canceled: Option<Arc<AtomicBool>>,
}


/// Watches the launch inbox and writes per-tab results off the UI thread.
pub struct Server {
    stop: mpsc::Sender<()>,
    worker: Option<JoinHandle<()>>,
}


impl Server {
    pub fn start(window: PathBuf) -> io::Result<(Self, mpsc::Receiver<OpenRequest>, Waker)> {
        let (stop, stopped) = mpsc::channel();
        let (incoming, requests) = mpsc::channel();
        let waker: Waker = Arc::default();
        let wake = waker.clone();
        let lock = lock_file(&window.join("live"))?;
        lock.lock()?;
        // The first request is published before the process starts, so the GUI can open it before drawing.
        let mut pending = Vec::new();
        read_requests(&window, &incoming, &wake, &mut pending)?;
        let worker = thread::Builder::new().name("kdiff4-launches".to_string()).spawn(move || {
            loop {
                if let Err(error) = read_requests(&window, &incoming, &wake, &mut pending) {
                    log::error!("cannot read launch requests: {error}");
                }
                write_results(&mut pending, &wake);
                if stopped.recv_timeout(POLL_INTERVAL) != Err(mpsc::RecvTimeoutError::Timeout) {
                    break;
                }
            }
            write_results(&mut pending, &wake);
            drop(lock);
            let _ = fs::remove_file(window.join("live"));
            let _ = fs::remove_dir(window);
        })?;
        Ok((Self { stop, worker: Some(worker) }, requests, waker))
    }
}


impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.stop.send(());
        if let Some(worker) = self.worker.take() && worker.join().is_err() {
            log::error!("launch worker panicked");
        }
    }
}


fn read_requests(
    window: &Path,
    incoming: &mpsc::Sender<OpenRequest>,
    wake: &Waker,
    pending: &mut Vec<PendingLaunch>,
) -> io::Result<()> {
    let mut requests = fs::read_dir(window)?.collect::<io::Result<Vec<_>>>()?;
    requests.sort_by_key(|entry| entry.file_name());
    for entry in requests {
        if !entry.file_name().to_string_lossy().starts_with("open-") {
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
                    OpenCompletion::TabClosed { result: completion, canceled: flag }
                };
                if incoming.send(OpenRequest { document, completion }).is_err() {
                    fs::rename(claimed, path.join(REQUEST))?;
                    break;
                }
                if let Some(wake) = wake.get() {
                    wake();
                }
            }
            Err(error) => log::error!("cannot open launch request: {error:#}"),
        }
        pending.push(PendingLaunch { path, completion: completed, canceled });
    }
    Ok(())
}


fn read_invocation(path: &Path) -> anyhow::Result<Invocation> {
    Ok(serde_json::from_slice(&fs::read(path)?)?)
}


fn write_results(pending: &mut Vec<PendingLaunch>, wake: &Waker) {
    pending.retain(|launch| {
        let success = match launch.completion.try_recv() {
            Ok(success) => Some(success),
            Err(mpsc::TryRecvError::Disconnected) => Some(false),
            Err(mpsc::TryRecvError::Empty) => None,
        };
        if let Some(success) = success {
            let writing = launch.path.join("writing");
            if let Err(error) = fs::write(&writing, if success { b"1" } else { b"0" }).and_then(|()| fs::rename(&writing, launch.path.join(RESULT))) {
                log::error!("cannot write the tab result: {error}");
                let _ = fs::remove_file(launch.path.join(CLAIMED));
            }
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
        for document in [OpenDocument::Restore, OpenDocument::OpenDialog] {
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

    #[test]
    fn running_window_receives_both_launches_and_reports_their_results_independently() {
        let root = TestDirectory::new();
        let name = unique_name("window");
        let window = root.0.join(&name);
        fs::create_dir(&window).unwrap();
        let (server, incoming, _) = Server::start(window.clone()).unwrap();
        fs::write(root.0.join("current"), name).unwrap();
        assert_eq!(current_window(&root.0).unwrap(), Some(window.clone()));

        let first = PendingRequest::publish(&window, &serde_json::to_vec(&merge_request("first.txt")).unwrap(), true).unwrap();
        let second = PendingRequest::publish(&window, &serde_json::to_vec(&merge_request("second.txt")).unwrap(), true).unwrap();
        for _ in 0..2 {
            let OpenRequest { document, completion } = incoming.recv_timeout(Duration::from_secs(5)).unwrap();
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
        let (_server, incoming, _) = Server::start(window.0.clone()).unwrap();
        let request = incoming.try_recv().unwrap();
        assert_eq!(request.document, launch.document.document());
        assert!(matches!(request.completion, OpenCompletion::TabClosed { .. }));
    }

    #[test]
    fn dispatched_launch_request_is_acknowledged_without_waiting_for_the_tab_to_close() {
        let window = TestDirectory::new();
        let (server, incoming, _) = Server::start(window.0.clone()).unwrap();
        let launch = Invocation { document: LaunchFiles::new(OpenDocument::OpenDialog).unwrap(), dispatched: true };
        let pending = PendingRequest::publish(&window.0, &serde_json::to_vec(&launch).unwrap(), false).unwrap();
        let request = incoming.recv_timeout(Duration::from_secs(5)).unwrap();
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
        let (server, incoming, waker) = Server::start(window.0.clone()).unwrap();
        let woke = Arc::new(AtomicBool::new(false));
        let woke_flag = woke.clone();
        let _ = waker.set(Box::new(move || woke_flag.store(true, Ordering::Release)));
        let mut pending = PendingRequest::publish(&window.0, &serde_json::to_vec(&merge_request("canceled.txt")).unwrap(), true).unwrap();
        let request_dir = pending.path.clone();
        let OpenRequest { completion, .. } = incoming.recv_timeout(Duration::from_secs(5)).unwrap();
        let OpenCompletion::TabClosed { result: _result, canceled } = completion else { panic!("expected a tab result") };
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
        let (_server, incoming, _) = Server::start(window.0.clone()).unwrap();
        assert!(incoming.try_recv().is_err());
        assert!(!request_dir.exists());
    }
}
