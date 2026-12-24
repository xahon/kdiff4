use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use super::AiError;
use super::sha256::Sha256;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(20);
/// How long one request may take. A longer download goes on with another request, so a stalled connection is noticed within this time.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(60);
const RETRY_DELAY: Duration = if cfg!(test) { Duration::from_millis(5) } else { Duration::from_secs(1) };
const LOCK_POLL_INTERVAL: Duration = Duration::from_millis(100);
const PROGRESS_INTERVAL: Duration = Duration::from_millis(250);
const MAX_FRUITLESS_REQUESTS: u32 = 3;
const CHUNK_BYTES: usize = 256 * 1024;


/// A file with a known size and checksum.
#[derive(Debug, Clone, Copy)]
pub(super) struct RemoteFile<'a> {
    pub(super) url: &'a str,
    pub(super) size: u64,
    pub(super) sha256: &'a str,
}


#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum DownloadStep {
    Downloading,
    Checking,
}


/// Held while files are being installed, so that two windows never write the same file. The system releases it when the process ends, however it ends.
pub(super) struct InstallLock(#[expect(dead_code, reason = "holds the lock until dropped")] File);


impl InstallLock {
    /// Waits until no other window holds the lock at `path`; `on_wait` is called once if it has to wait.
    pub(super) fn acquire(path: &Path, cancel: &AtomicBool, on_wait: impl FnOnce()) -> Result<Self, AiError> {
        let cannot_lock = |error: std::io::Error| format!("cannot lock {}: {error}", path.display());
        let file = OpenOptions::new().create(true).truncate(false).write(true).open(path).map_err(cannot_lock)?;
        let mut on_wait = Some(on_wait);
        loop {
            match file.try_lock() {
                Ok(()) => return Ok(Self(file)),
                Err(TryLockError::WouldBlock) => {
                    if let Some(on_wait) = on_wait.take() {
                        on_wait();
                    }
                    pause(LOCK_POLL_INTERVAL, cancel)?;
                }
                Err(TryLockError::Error(error)) => return Err(cannot_lock(error).into()),
            }
        }
    }
}


enum FetchError {
    Canceled,
    /// Another request may go better.
    Interrupted(String),
    Fatal(String),
}


/// Downloads `remote` to `dest`. The bytes are collected in `<dest>.part`, which a later call continues, and `dest` appears only after the checksum was found right.
pub(super) fn download(remote: &RemoteFile<'_>, dest: &Path, cancel: &AtomicBool, on_progress: &mut dyn FnMut(DownloadStep, u64, u64)) -> Result<(), AiError> {
    let part = part_path(dest);
    let cannot_write = |error: std::io::Error| format!("cannot write {}: {error}", part.display());
    let mut file = OpenOptions::new().create(true).truncate(false).read(true).write(true).open(&part).map_err(cannot_write)?;
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .https_only(remote.url.starts_with("https://"))
        .http_status_as_error(false)
        .timeout_connect(Some(CONNECT_TIMEOUT))
        .timeout_global(Some(REQUEST_TIMEOUT))
        .user_agent("kdiff4")
        .build()
        .into();
    let mut fruitless = 0;
    loop {
        if cancel.load(Ordering::Acquire) {
            return Err(AiError::Canceled);
        }
        let mut existing = file.metadata().map_err(cannot_write)?.len();
        if existing > remote.size {
            file.set_len(0).map_err(cannot_write)?;
            existing = 0;
        }
        if existing == remote.size {
            break;
        }
        let reason = match fetch(&agent, remote, &mut file, existing, cancel, on_progress) {
            Ok(()) => "the server closed the connection".to_string(),
            Err(FetchError::Interrupted(reason)) => reason,
            Err(FetchError::Canceled) => return Err(AiError::Canceled),
            Err(FetchError::Fatal(reason)) => return Err(AiError::Unavailable(format!("download failed: {reason}"))),
        };
        let received = file.metadata().map_err(cannot_write)?.len();
        if received == remote.size {
            break;
        }
        fruitless = if received > existing { 0 } else { fruitless + 1 };
        if fruitless == MAX_FRUITLESS_REQUESTS {
            return Err(AiError::Unavailable(format!("download failed: {reason}")));
        }
        log::warn!("ai: download interrupted at {received} of {} bytes ({reason}); continuing", remote.size);
        pause(RETRY_DELAY, cancel)?;
    }
    file.flush().map_err(cannot_write)?;
    let digest = file_digest(&mut file, remote.size, cancel, on_progress)?;
    drop(file);
    if digest != remote.sha256 {
        let _ = fs::remove_file(&part);
        return Err(AiError::Unavailable("the downloaded file is damaged: its checksum is wrong, so it was deleted".to_string()));
    }
    if dest.exists() {
        let _ = fs::remove_file(dest);
    }
    fs::rename(&part, dest).map_err(|error| format!("cannot write {}: {error}", dest.display()))?;
    Ok(())
}


/// Makes one request for the bytes from `existing` on and writes what arrives.
fn fetch(agent: &ureq::Agent, remote: &RemoteFile<'_>, file: &mut File, existing: u64, cancel: &AtomicBool, on_progress: &mut dyn FnMut(DownloadStep, u64, u64)) -> Result<(), FetchError> {
    let mut request = agent.get(remote.url);
    if existing > 0 {
        request = request.header("Range", format!("bytes={existing}-"));
    }
    let mut response = request.call().map_err(|error| FetchError::Interrupted(error.to_string()))?;
    let start = match response.status().as_u16() {
        206 if range_start(&response) == Some(existing) => existing,
        200 => 0,
        status @ (408 | 416 | 429 | 500..=599) => return Err(FetchError::Interrupted(format!("the server answered with HTTP {status}"))),
        status => return Err(FetchError::Fatal(format!("the server answered with HTTP {status}"))),
    };
    let cannot_write = |error: std::io::Error| FetchError::Fatal(format!("cannot write the file: {error}"));
    file.set_len(start).map_err(cannot_write)?;
    file.seek(SeekFrom::Start(start)).map_err(cannot_write)?;
    let mut received = start;
    on_progress(DownloadStep::Downloading, received, remote.size);
    let mut last_report = Instant::now();
    let mut reader = response.body_mut().as_reader().take(remote.size - start);
    let mut buffer = vec![0u8; CHUNK_BYTES];
    loop {
        if cancel.load(Ordering::Acquire) {
            return Err(FetchError::Canceled);
        }
        let read = reader.read(&mut buffer).map_err(|error| FetchError::Interrupted(error.to_string()))?;
        if read == 0 {
            return Ok(());
        }
        file.write_all(&buffer[..read]).map_err(cannot_write)?;
        received += read as u64;
        if last_report.elapsed() >= PROGRESS_INTERVAL {
            on_progress(DownloadStep::Downloading, received, remote.size);
            last_report = Instant::now();
        }
    }
}


fn range_start(response: &ureq::http::Response<ureq::Body>) -> Option<u64> {
    let range = response.headers().get("content-range")?.to_str().ok()?;
    range.strip_prefix("bytes ")?.split('-').next()?.parse().ok()
}


fn file_digest(file: &mut File, size: u64, cancel: &AtomicBool, on_progress: &mut dyn FnMut(DownloadStep, u64, u64)) -> Result<String, AiError> {
    let cannot_read = |error: std::io::Error| format!("cannot read the downloaded file: {error}");
    file.seek(SeekFrom::Start(0)).map_err(cannot_read)?;
    on_progress(DownloadStep::Checking, 0, size);
    let mut hasher = Sha256::new();
    let mut buffer = vec![0u8; CHUNK_BYTES];
    let mut checked = 0;
    let mut last_report = Instant::now();
    loop {
        if cancel.load(Ordering::Acquire) {
            return Err(AiError::Canceled);
        }
        let read = file.read(&mut buffer).map_err(cannot_read)?;
        if read == 0 {
            return Ok(hasher.finish());
        }
        hasher.update(&buffer[..read]);
        checked += read as u64;
        if last_report.elapsed() >= PROGRESS_INTERVAL {
            on_progress(DownloadStep::Checking, checked, size);
            last_report = Instant::now();
        }
    }
}


fn part_path(dest: &Path) -> PathBuf {
    let mut name = dest.file_name().unwrap_or_default().to_os_string();
    name.push(".part");
    dest.with_file_name(name)
}


fn pause(duration: Duration, cancel: &AtomicBool) -> Result<(), AiError> {
    let deadline = Instant::now() + duration;
    loop {
        if cancel.load(Ordering::Acquire) {
            return Err(AiError::Canceled);
        }
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Ok(());
        }
        thread::sleep(left.min(LOCK_POLL_INTERVAL));
    }
}


#[cfg(test)]
mod tests {
    use std::net::TcpListener;
    use std::sync::mpsc;
    use std::thread::JoinHandle;

    use super::super::sha256::hex_digest;
    use super::super::test_dir::TestDir;
    use super::*;

    const PAYLOAD: &[u8] = b"GGUFtest-model-bytes-0123456789";

    /// Answers one request per entry and returns the first byte each request asked for.
    enum Answer {
        Range,
        /// The requested range, but the connection closes after this many bytes.
        Cut(usize),
        IgnoreRange,
        Status(u16),
    }

    fn serve(answers: Vec<Answer>) -> (String, JoinHandle<Vec<usize>>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("Test: bind mock server");
        let url = format!("http://{}/model.gguf", listener.local_addr().expect("Test: mock address"));
        let handle = thread::spawn(move || {
            answers
                .into_iter()
                .map(|answer| {
                    let (mut stream, _) = listener.accept().expect("Test: accept");
                    let mut request = Vec::new();
                    let mut byte = [0u8; 1];
                    while !request.ends_with(b"\r\n\r\n") && stream.read(&mut byte).unwrap_or(0) == 1 {
                        request.push(byte[0]);
                    }
                    let text = String::from_utf8_lossy(&request).to_ascii_lowercase();
                    let start = text.lines().find_map(|line| line.strip_prefix("range: bytes=")?.strip_suffix('-')?.parse::<usize>().ok()).unwrap_or(0);
                    let body = &PAYLOAD[start.min(PAYLOAD.len())..];
                    let (head, body) = match answer {
                        Answer::Status(status) => (format!("HTTP/1.1 {status} Answer\r\nContent-Length: 0\r\n"), &PAYLOAD[..0]),
                        Answer::IgnoreRange => (format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n", PAYLOAD.len()), PAYLOAD),
                        Answer::Range | Answer::Cut(_) => {
                            let sent = if let Answer::Cut(length) = answer { &body[..length] } else { body };
                            let status = if start > 0 { format!("206 Partial Content\r\nContent-Range: bytes {start}-{}/{}", PAYLOAD.len() - 1, PAYLOAD.len()) } else { "200 OK".to_string() };
                            (format!("HTTP/1.1 {status}\r\nContent-Length: {}\r\n", body.len()), sent)
                        }
                    };
                    stream.write_all(format!("{head}Connection: close\r\n\r\n").as_bytes()).expect("Test: write header");
                    stream.write_all(body).expect("Test: write body");
                    start
                })
                .collect()
        });
        (url, handle)
    }

    fn fetch_payload(url: &str, dest: &Path) -> Result<Vec<(DownloadStep, u64, u64)>, AiError> {
        let sha256 = hex_digest(PAYLOAD);
        let mut seen = Vec::new();
        let remote = RemoteFile { url, size: PAYLOAD.len() as u64, sha256: &sha256 };
        download(&remote, dest, &AtomicBool::new(false), &mut |step, done, total| seen.push((step, done, total)))?;
        Ok(seen)
    }

    #[test]
    fn a_download_continues_the_part_file() {
        let dir = TestDir::new("download-resume");
        let dest = dir.path().join("model.gguf");
        fs::write(part_path(&dest), &PAYLOAD[..8]).expect("Test: seed part");
        let (url, server) = serve(vec![Answer::Range]);
        let seen = fetch_payload(&url, &dest).expect("Test: download succeeds");
        assert_eq!(server.join().expect("Test: server ends"), [8]);
        assert_eq!(fs::read(&dest).expect("Test: read result"), PAYLOAD);
        assert!(!part_path(&dest).exists());
        let size = PAYLOAD.len() as u64;
        assert_eq!(seen, [(DownloadStep::Downloading, 8, size), (DownloadStep::Checking, 0, size)]);
    }

    #[test]
    fn a_dropped_connection_or_a_busy_server_is_retried_from_where_it_stopped() {
        let dir = TestDir::new("download-retry");
        let dest = dir.path().join("model.gguf");
        let (url, server) = serve(vec![Answer::Cut(5), Answer::Status(503), Answer::Cut(4), Answer::Range]);
        fetch_payload(&url, &dest).expect("Test: download succeeds");
        assert_eq!(server.join().expect("Test: server ends"), [0, 5, 5, 9]);
        assert_eq!(fs::read(&dest).expect("Test: read result"), PAYLOAD);
    }

    #[test]
    fn a_server_without_range_support_starts_over() {
        let dir = TestDir::new("download-restart");
        let dest = dir.path().join("model.gguf");
        fs::write(part_path(&dest), b"other bytes").expect("Test: seed part");
        let (url, server) = serve(vec![Answer::IgnoreRange]);
        fetch_payload(&url, &dest).expect("Test: download succeeds");
        server.join().expect("Test: server ends");
        assert_eq!(fs::read(&dest).expect("Test: read result"), PAYLOAD);
    }

    #[test]
    fn a_complete_part_file_needs_no_request() {
        let dir = TestDir::new("download-complete");
        let dest = dir.path().join("model.gguf");
        fs::write(part_path(&dest), PAYLOAD).expect("Test: seed part");
        fetch_payload("http://127.0.0.1:1/model.gguf", &dest).expect("Test: only the check is left");
        assert_eq!(fs::read(&dest).expect("Test: read result"), PAYLOAD);
    }

    #[test]
    fn a_wrong_checksum_deletes_the_file() {
        let dir = TestDir::new("download-damaged");
        let dest = dir.path().join("model.gguf");
        fs::write(part_path(&dest), vec![b'x'; PAYLOAD.len()]).expect("Test: seed part");
        let error = fetch_payload("http://127.0.0.1:1/model.gguf", &dest).expect_err("Test: damaged file is refused");
        assert!(error.to_string().contains("checksum"), "{error}");
        assert!(!dest.exists() && !part_path(&dest).exists());
    }

    #[test]
    fn a_missing_file_fails_at_once_and_a_dead_server_after_a_few_tries() {
        let dir = TestDir::new("download-fail");
        let dest = dir.path().join("model.gguf");
        let (url, server) = serve(vec![Answer::Status(404)]);
        assert!(fetch_payload(&url, &dest).expect_err("Test: no such file").to_string().contains("HTTP 404"));
        server.join().expect("Test: one request");
        let (url, server) = serve((0..MAX_FRUITLESS_REQUESTS).map(|_| Answer::Status(500)).collect());
        assert!(fetch_payload(&url, &dest).expect_err("Test: server is broken").to_string().contains("HTTP 500"));
        server.join().expect("Test: bounded requests");
    }

    #[test]
    fn a_second_window_waits_for_the_first_one() {
        let dir = TestDir::new("download-lock");
        let path = dir.path().join("install.lock");
        let cancel = AtomicBool::new(false);
        let first = InstallLock::acquire(&path, &cancel, || panic!("Test: nobody holds the lock")).expect("Test: free lock");
        let (waiting_tx, waiting_rx) = mpsc::channel();
        thread::scope(|scope| {
            let second = scope.spawn(|| InstallLock::acquire(&path, &cancel, || waiting_tx.send(()).expect("Test: report")).map(|_| ()));
            waiting_rx.recv().expect("Test: the second one waits");
            drop(first);
            assert_eq!(second.join().expect("Test: joined"), Ok(()));
        });
        let _held = InstallLock::acquire(&path, &cancel, || {}).expect("Test: free again");
        cancel.store(true, Ordering::Release);
        assert_eq!(InstallLock::acquire(&path, &cancel, || {}).map(|_| ()), Err(AiError::Canceled));
    }
}
