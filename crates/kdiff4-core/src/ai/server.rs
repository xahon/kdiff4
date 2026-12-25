use std::collections::VecDeque;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use kdiff4_protocol::AiDevice;
use serde_json::Value;

use super::AiError;

/// Long enough for the larger model to be read from a hard disk.
const HEALTH_TIMEOUT: Duration = Duration::from_secs(300);
const LOCAL_REQUEST_TIMEOUT: Duration = Duration::from_secs(2);
const HEALTH_POLL_INTERVAL: Duration = Duration::from_millis(150);
const LOG_CATCH_UP: Duration = Duration::from_millis(500);
const LOG_LINE_LIMIT: usize = 40;
const CTX_SIZE: &str = "8192";
/// The lowest level at which llama-server logs how many layers went to the GPU. It doesn't log prompts at this level.
const LOG_VERBOSITY: &str = "4";
const CPU_ONLY_ARGS: [&str; 4] = ["--device", "none", "--n-gpu-layers", "0"];
const SERVER_NAME: &str = "llama-server";


/// An HTTP client for the server on this computer. It ignores the proxy settings and never follows a redirect, so nothing it sends can leave the computer. An error status is returned as a response.
pub(super) fn loopback_agent(connect_timeout: Duration, timeout: Duration) -> ureq::Agent {
    ureq::Agent::config_builder()
        .proxy(None)
        .max_redirects(0)
        .http_status_as_error(false)
        .timeout_connect(Some(connect_timeout))
        .timeout_global(Some(timeout))
        .build()
        .into()
}


pub(super) fn server_executable_name() -> String {
    format!("{SERVER_NAME}{}", std::env::consts::EXE_SUFFIX)
}


/// Starts a program without a console window.
pub(super) fn background_command(program: impl AsRef<std::ffi::OsStr>) -> Command {
    #[cfg_attr(not(windows), expect(unused_mut, reason = "only Windows needs a flag"))]
    let mut command = Command::new(program);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    command
}


#[derive(Default)]
struct ServerLog {
    tail: VecDeque<String>,
    device: Option<AiDevice>,
}


impl ServerLog {
    fn push(&mut self, line: String) {
        if let Some(device) = offloaded_device(&line) {
            self.device = Some(device);
        }
        if self.tail.len() == LOG_LINE_LIMIT {
            self.tail.pop_front();
        }
        self.tail.push_back(line);
    }
}


/// Reads where the model went from a log line such as `offloaded 29/29 layers to GPU`.
fn offloaded_device(line: &str) -> Option<AiDevice> {
    let (_, rest) = line.split_once("offloaded ")?;
    let (counts, _) = rest.split_once(" layers to GPU")?;
    let (gpu, total) = counts.split_once('/')?;
    let (gpu_layers, total_layers) = (gpu.trim().parse().ok()?, total.trim().parse().ok()?);
    Some(match gpu_layers {
        0 => AiDevice::Cpu,
        _ if gpu_layers >= total_layers => AiDevice::Gpu,
        _ => AiDevice::Split { gpu_layers, total_layers },
    })
}


/// Notes that a server runs, so that a later start can stop it if this process ends without doing so. The file is named after the server's process id, holds its port, and stays locked for as long as this process lives.
struct ServerRecord {
    path: PathBuf,
    file: Option<File>,
}


impl ServerRecord {
    fn create(records_dir: &Path, server_pid: u32, port: u16) -> io::Result<Self> {
        fs::create_dir_all(records_dir)?;
        let path = records_dir.join(server_pid.to_string());
        let mut file = File::create(&path)?;
        file.lock()?;
        file.write_all(port.to_string().as_bytes())?;
        Ok(Self { path, file: Some(file) })
    }
}


impl Drop for ServerRecord {
    fn drop(&mut self) {
        self.file.take();
        let _ = fs::remove_file(&self.path);
    }
}


/// Stops the servers that a crashed Kdiff4 left behind; they would keep the model in memory for good. Only a `llama-server` that serves a model from `models_dir` is stopped.
pub(super) fn stop_abandoned_servers(records_dir: &Path, models_dir: &Path) {
    let stopped = |pid: u32, port: u16| -> io::Result<bool> {
        if !process_name(pid)?.is_some_and(|name| name.starts_with(SERVER_NAME)) {
            return Ok(true);
        }
        if !serves_model_from(port, models_dir) {
            return Ok(false);
        }
        log::warn!("ai: stopping llama-server {pid}, left behind by an earlier run");
        stop_process(pid)
    };
    clear_abandoned_records(records_dir, stopped);
}


/// Calls `stop` with the process id and port of every record whose owner is gone, and deletes the record if it returns `true`.
fn clear_abandoned_records(records_dir: &Path, stop: impl Fn(u32, u16) -> io::Result<bool>) {
    let Ok(entries) = fs::read_dir(records_dir) else { return };
    for path in entries.flatten().map(|entry| entry.path()) {
        let Some(pid) = path.file_name().and_then(|name| name.to_str()?.parse::<u32>().ok()) else { continue };
        let Ok(mut file) = OpenOptions::new().read(true).write(true).open(&path) else { continue };
        if file.try_lock().is_err() {
            continue;
        }
        let mut text = String::new();
        let port = file.read_to_string(&mut text).ok().and_then(|_| text.trim().parse::<u16>().ok());
        let finished = match port {
            Some(port) => stop(pid, port).unwrap_or_else(|error| {
                log::warn!("ai: cannot check the llama-server {pid} of an earlier run: {error}");
                false
            }),
            None => false,
        };
        drop(file);
        if finished {
            let _ = fs::remove_file(&path);
        }
    }
}


fn serves_model_from(port: u16, models_dir: &Path) -> bool {
    let agent = loopback_agent(LOCAL_REQUEST_TIMEOUT, LOCAL_REQUEST_TIMEOUT);
    let Ok(mut response) = agent.get(format!("http://127.0.0.1:{port}/props")).call() else { return false };
    let properties = response.body_mut().read_to_string().ok().and_then(|text| serde_json::from_str::<Value>(&text).ok());
    properties.is_some_and(|properties| properties["model_path"].as_str().is_some_and(|path| Path::new(path).starts_with(models_dir)))
}


/// The file name of the running program with this process id, or `None` if there is none.
fn process_name(pid: u32) -> io::Result<Option<String>> {
    if cfg!(windows) {
        let output = background_command(r"C:\Windows\System32\tasklist.exe").args(["/FI", &format!("PID eq {pid}"), "/FO", "CSV", "/NH"]).output()?;
        if !output.status.success() {
            return Err(io::Error::other("tasklist failed"));
        }
        let text = String::from_utf8_lossy(&output.stdout);
        Ok(text.trim().strip_prefix('"').and_then(|rest| rest.split('"').next()).map(str::to_string))
    } else {
        let output = background_command("ps").args(["-p", &pid.to_string(), "-o", "comm="]).output()?;
        let text = String::from_utf8_lossy(&output.stdout);
        Ok(Path::new(text.trim()).file_name().map(|name| name.to_string_lossy().into_owned()))
    }
}


fn stop_process(pid: u32) -> io::Result<bool> {
    let pid = pid.to_string();
    let output = if cfg!(windows) {
        background_command(r"C:\Windows\System32\taskkill.exe").args(["/PID", &pid, "/F"]).output()?
    } else {
        background_command("kill").args(["-9", &pid]).output()?
    };
    Ok(output.status.success())
}


/// A running local `llama-server` process bound strictly to `127.0.0.1`. Killed cleanly on `Drop`.
pub(super) struct ManagedServer {
    child: Child,
    port: u16,
    log: Arc<Mutex<ServerLog>>,
    device: Option<AiDevice>,
    _record: Option<ServerRecord>,
}


impl ManagedServer {
    pub(super) fn endpoint(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }

    /// Where the model runs, or `None` if the server didn't say.
    pub(super) fn device(&self) -> Option<AiDevice> {
        self.device
    }

    pub(super) fn is_alive(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }

    /// Starts `llama-server` on a free loopback port. The server puts as much of the model on the GPU as fits; if that fails, it is started again on the CPU alone.
    pub(super) fn start(server_exe: &Path, model_file: &Path, records_dir: &Path, cancel: &AtomicBool) -> Result<Self, AiError> {
        match start_with(server_exe, model_file, records_dir, &[], cancel) {
            Ok(server) => Ok(server),
            Err(AiError::Canceled) => Err(AiError::Canceled),
            Err(gpu_error) => {
                log::warn!("ai: GPU startup failed ({gpu_error}); retrying with CPU");
                let mut server = start_with(server_exe, model_file, records_dir, &CPU_ONLY_ARGS, cancel)?;
                server.device = Some(AiDevice::Cpu);
                Ok(server)
            }
        }
    }

    /// The end of the server's log, which says why it stopped.
    pub(super) fn recent_log(&self) -> String {
        let log = self.log.lock().unwrap_or_else(PoisonError::into_inner);
        log.tail.iter().cloned().collect::<Vec<_>>().join(" | ")
    }

    fn logged_device(&self) -> Option<AiDevice> {
        let deadline = Instant::now() + LOG_CATCH_UP;
        loop {
            let device = self.log.lock().unwrap_or_else(PoisonError::into_inner).device;
            if device.is_some() || Instant::now() >= deadline {
                return device;
            }
            thread::sleep(Duration::from_millis(20));
        }
    }
}


impl Drop for ManagedServer {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}


fn start_with(server_exe: &Path, model_file: &Path, records_dir: &Path, device_args: &[&str], cancel: &AtomicBool) -> Result<ManagedServer, AiError> {
    if cancel.load(Ordering::Acquire) {
        return Err(AiError::Canceled);
    }
    let listener = TcpListener::bind("127.0.0.1:0").map_err(|error| format!("cannot allocate local port: {error}"))?;
    let port = listener.local_addr().map_err(|error| format!("cannot read local port: {error}"))?.port();
    drop(listener);
    let mut command = background_command(server_exe);
    if let Some(parent) = server_exe.parent() {
        command.current_dir(parent);
    }
    command
        .arg("--model")
        .arg(model_file)
        .args(["--host", "127.0.0.1", "--port", &port.to_string(), "--ctx-size", CTX_SIZE, "--parallel", "1", "--no-webui", "--offline", "--log-verbosity", LOG_VERBOSITY])
        .args(device_args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    let mut child = command
        .spawn()
        .map_err(|error| format!("cannot start {}: {error}", server_exe.display()))?;
    let record = ServerRecord::create(records_dir, child.id(), port).inspect_err(|error| log::warn!("ai: cannot note the running llama-server: {error}")).ok();
    let log = Arc::new(Mutex::new(ServerLog::default()));
    if let Some(stderr) = child.stderr.take() {
        let log = log.clone();
        let _ = thread::Builder::new().name("kdiff4-ai-log".to_string()).spawn(move || {
            let mut reader = BufReader::new(stderr);
            let mut line = Vec::new();
            while reader.read_until(b'\n', &mut line).is_ok_and(|read| read > 0) {
                let text = String::from_utf8_lossy(&line).trim_end().to_string();
                line.clear();
                log::debug!("llama-server: {text}");
                log.lock().unwrap_or_else(PoisonError::into_inner).push(text);
            }
        });
    }
    let mut server = ManagedServer { child, port, log, device: None, _record: record };
    wait_for_health(&mut server, cancel)?;
    server.device = server.logged_device();
    Ok(server)
}


fn wait_for_health(server: &mut ManagedServer, cancel: &AtomicBool) -> Result<(), AiError> {
    let url = format!("{}/health", server.endpoint());
    let agent = loopback_agent(LOCAL_REQUEST_TIMEOUT, LOCAL_REQUEST_TIMEOUT);
    let deadline = Instant::now() + HEALTH_TIMEOUT;
    loop {
        if cancel.load(Ordering::Acquire) {
            return Err(AiError::Canceled);
        }
        match server.child.try_wait() {
            Ok(Some(status)) => {
                let tail = server.recent_log();
                let detail = if tail.is_empty() { format!("exit status {status}") } else { format!("exit status {status}: {tail}") };
                return Err(AiError::Unavailable(format!("llama-server exited during startup ({detail})")));
            }
            Ok(None) => {}
            Err(error) => return Err(AiError::Unavailable(format!("cannot check llama-server status: {error}"))),
        }
        if let Ok(response) = agent.get(&url).call()
            && response.status().as_u16() == 200
        {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(AiError::Unavailable(format!("timed out waiting for llama-server to load the model: {}", server.recent_log())));
        }
        thread::sleep(HEALTH_POLL_INTERVAL);
    }
}


#[cfg(test)]
impl ManagedServer {
    /// Wraps any process, so that tests need no model.
    pub(super) fn from_child(child: Child) -> Self {
        Self { child, port: 1, log: Arc::default(), device: None, _record: None }
    }
}


#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::super::test_dir::TestDir;
    use super::*;

    #[test]
    fn the_log_says_where_the_model_runs() {
        assert_eq!(offloaded_device("load_tensors: offloaded 29/29 layers to GPU"), Some(AiDevice::Gpu));
        assert_eq!(offloaded_device("load_tensors: offloaded 31/49 layers to GPU"), Some(AiDevice::Split { gpu_layers: 31, total_layers: 49 }));
        assert_eq!(offloaded_device("load_tensors: offloaded 0/29 layers to GPU"), Some(AiDevice::Cpu));
        assert_eq!(offloaded_device("load_tensors: offloading output layer to GPU"), None);
        let mut log = ServerLog::default();
        for number in 0..LOG_LINE_LIMIT + 5 {
            log.push(format!("line {number}"));
        }
        assert_eq!((log.tail.len(), log.tail[0].as_str()), (LOG_LINE_LIMIT, "line 5"));
    }

    #[test]
    fn only_records_of_dead_owners_are_cleared() {
        let dir = TestDir::new("server-records");
        let live = ServerRecord::create(dir.path(), 11, 4001).expect("Test: live record");
        fs::write(dir.path().join("12"), "4002").expect("Test: abandoned record");
        fs::write(dir.path().join("13"), "4003").expect("Test: record of a server that can't be stopped");
        let asked = Mutex::new(Vec::new());
        clear_abandoned_records(dir.path(), |pid, port| {
            asked.lock().expect("Test: list").push((pid, port));
            Ok(pid == 12)
        });
        let mut asked = asked.into_inner().expect("Test: list");
        asked.sort_unstable();
        assert_eq!(asked, [(12, 4002), (13, 4003)]);
        assert!(dir.path().join("11").exists() && !dir.path().join("12").exists() && dir.path().join("13").exists());
        drop(live);
        assert!(!dir.path().join("11").exists());
    }

    #[test]
    fn a_process_is_found_by_its_id() {
        let own_name = std::env::current_exe().expect("Test: own path").file_name().expect("Test: own name").to_string_lossy().into_owned();
        let found = process_name(std::process::id()).expect("Test: lookup works").expect("Test: this process runs");
        assert!(own_name.starts_with(found.trim_end_matches(".exe")), "{found} is not {own_name}");
        assert_eq!(process_name(i32::MAX as u32 - 1).expect("Test: lookup works"), None);
    }

    #[test]
    fn a_process_that_is_not_llama_server_is_never_stopped() {
        let dir = TestDir::new("server-other");
        let records = dir.path().join("servers");
        fs::create_dir_all(&records).expect("Test: folder");
        let own = records.join(std::process::id().to_string());
        fs::write(&own, "1").expect("Test: stale record with a reused process id");
        stop_abandoned_servers(&records, dir.path());
        assert!(!own.exists());
    }
}
