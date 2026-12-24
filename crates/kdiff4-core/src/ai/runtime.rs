use std::collections::VecDeque;
use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use kdiff4_protocol::AiModel;
use serde::Deserialize;

use super::AiError;

const AI_DIR_ENV: &str = "KDIFF4_AI_DIR";
const LLAMA_RELEASES_URL: &str = "https://api.github.com/repos/ggml-org/llama.cpp/releases?per_page=10";
const API_TIMEOUT: Duration = Duration::from_secs(20);
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(60 * 60);
const HEALTH_TIMEOUT: Duration = Duration::from_secs(120);
const HEALTH_REQUEST_TIMEOUT: Duration = Duration::from_secs(2);
const HEALTH_POLL_INTERVAL: Duration = Duration::from_millis(150);
const PROGRESS_INTERVAL: Duration = Duration::from_millis(100);
const CHUNK_BYTES: usize = 64 * 1024;
const STDERR_LINE_LIMIT: usize = 40;
const CTX_SIZE: &str = "8192";
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;


#[derive(Deserialize)]
struct GithubRelease {
    #[serde(default)]
    tag_name: String,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    prerelease: bool,
    #[serde(default)]
    assets: Vec<GithubAsset>,
}


#[derive(Deserialize)]
struct GithubAsset {
    name: String,
    #[serde(default)]
    size: u64,
    browser_download_url: String,
}


pub(crate) fn ai_root_dir() -> PathBuf {
    if let Some(override_dir) = std::env::var_os(AI_DIR_ENV).filter(|value| !value.is_empty()) {
        return PathBuf::from(override_dir);
    }
    dirs::data_local_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join("kdiff4")
        .join("ai")
}


pub(crate) fn runtime_dir(root: &Path) -> PathBuf {
    root.join("runtime")
}


pub(crate) fn models_dir(root: &Path) -> PathBuf {
    root.join("models")
}


pub(crate) fn model_path(root: &Path, model: AiModel) -> PathBuf {
    models_dir(root).join(model.filename())
}


/// Accepts only loopback HTTP URLs (`127.0.0.1`, `localhost`, `[::1]`) so external or cloud servers can never be contacted.
pub(crate) fn validate_loopback_url(url: &str) -> Result<String, AiError> {
    let trimmed = url.trim().trim_end_matches('/');
    let rest = trimmed
        .strip_prefix("http://")
        .ok_or_else(|| format!("AI endpoint must use http:// on loopback, got {trimmed:?}"))?;
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if authority.contains(['@', '\\']) {
        return Err(AiError::Unavailable("the AI endpoint must be a plain loopback address".to_string()));
    }
    let host = if let Some(bracketed) = authority.strip_prefix('[') {
        bracketed.split(']').next().unwrap_or("")
    } else {
        authority.split(':').next().unwrap_or("")
    };
    let loopback = host == "127.0.0.1" || host.eq_ignore_ascii_case("localhost") || host == "::1";
    if !loopback {
        return Err(AiError::Unavailable(format!("external AI endpoints are disabled; {host:?} is not a loopback address")));
    }
    Ok(trimmed.to_string())
}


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


pub(crate) fn platform_asset_suffixes() -> &'static [&'static str] {
    if cfg!(all(target_os = "windows", target_arch = "x86_64")) {
        &["-bin-win-vulkan-x64.zip", "-bin-win-cpu-x64.zip"]
    } else if cfg!(all(target_os = "windows", target_arch = "aarch64")) {
        &["-bin-win-vulkan-arm64.zip", "-bin-win-cpu-arm64.zip"]
    } else if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
        &["-bin-ubuntu-vulkan-x64.tar.gz", "-bin-ubuntu-x64.tar.gz"]
    } else if cfg!(all(target_os = "linux", target_arch = "aarch64")) {
        &["-bin-ubuntu-vulkan-arm64.tar.gz", "-bin-ubuntu-arm64.tar.gz"]
    } else if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
        &["-bin-macos-arm64.tar.gz"]
    } else if cfg!(all(target_os = "macos", target_arch = "x86_64")) {
        &["-bin-macos-x64.tar.gz"]
    } else {
        &[]
    }
}


pub(crate) fn server_executable_name() -> &'static str {
    if cfg!(windows) { "llama-server.exe" } else { "llama-server" }
}


/// Recursively searches `dir` up to depth 3 for `llama-server(.exe)`.
pub(crate) fn find_llama_server(dir: &Path) -> Option<PathBuf> {
    find_named(dir, server_executable_name(), 0)
}


fn find_named(dir: &Path, name: &str, depth: usize) -> Option<PathBuf> {
    if depth > 3 {
        return None;
    }
    let entries = fs::read_dir(dir).ok()?;
    let mut subdirs = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_file() && entry.file_name().to_string_lossy() == name {
            return Some(path);
        }
        if path.is_dir() {
            subdirs.push(path);
        }
    }
    for subdir in subdirs {
        if let Some(found) = find_named(&subdir, name, depth + 1) {
            return Some(found);
        }
    }
    None
}


/// Selects the best prebuilt `llama-server` release asset from the GitHub releases list JSON, skipping drafts, prereleases, and incomplete CI tags (e.g. `cudart-*`-only tags).
pub(crate) fn select_release_asset(releases_json: &str, suffixes: &[&str]) -> Option<(String, String, u64)> {
    let releases: Vec<GithubRelease> = serde_json::from_str(releases_json).ok()?;
    for suffix in suffixes {
        for release in releases.iter().filter(|release| !release.draft && !release.prerelease) {
            if let Some(asset) = release.assets.iter().find(|asset| asset.name.starts_with("llama-") && asset.name.ends_with(suffix)) {
                log::debug!("ai: selected runtime asset {} from release {}", asset.name, release.tag_name);
                return Some((asset.name.clone(), asset.browser_download_url.clone(), asset.size));
            }
        }
    }
    None
}


/// Ensures the private `llama-server` binary is installed under `root/runtime/`, downloading and extracting it if missing.
pub(crate) fn ensure_runtime(root: &Path, cancel: &AtomicBool, mut on_progress: impl FnMut(String, u64, u64)) -> Result<PathBuf, AiError> {
    let dir = runtime_dir(root);
    if let Some(exe) = find_llama_server(&dir) {
        return Ok(exe);
    }
    if cancel.load(Ordering::Acquire) {
        return Err(AiError::Canceled);
    }
    let suffixes = platform_asset_suffixes();
    if suffixes.is_empty() {
        return Err(AiError::Unavailable(format!("no prebuilt local AI runtime for {}/{}", std::env::consts::OS, std::env::consts::ARCH)));
    }
    on_progress("Fetching runtime info…".to_string(), 0, 0);
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(API_TIMEOUT))
        .user_agent(format!("kdiff4/{}", env!("CARGO_PKG_VERSION")))
        .build()
        .into();
    let mut response = agent
        .get(LLAMA_RELEASES_URL)
        .header("Accept", "application/vnd.github+json")
        .call()
        .map_err(|error| format!("cannot reach llama.cpp releases: {error}"))?;
    let json = response
        .body_mut()
        .with_config()
        .limit(8 * 1024 * 1024)
        .read_to_string()
        .map_err(|error| format!("cannot read llama.cpp releases: {error}"))?;
    let (name, url, size) = select_release_asset(&json, suffixes)
        .ok_or_else(|| "no matching llama-server binary found in recent releases".to_string())?;
    fs::create_dir_all(&dir).map_err(|error| format!("cannot create {}: {error}", dir.display()))?;
    let archive = dir.join(&name);
    let magic: &[u8] = if name.ends_with(".zip") { b"PK" } else { &[0x1F, 0x8B] };
    let mut phase_progress = |done: u64, total: u64| on_progress("Downloading runtime…".to_string(), done, total);
    download_file_resumable(&url, &archive, size, magic, cancel, &mut phase_progress)?;
    on_progress("Extracting runtime…".to_string(), 0, 0);
    let extracted = extract_archive(&archive, &dir);
    let _ = fs::remove_file(&archive);
    extracted?;
    let exe = find_llama_server(&dir)
        .ok_or_else(|| format!("extracted runtime archive {name} did not contain {}", server_executable_name()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Ok(metadata) = fs::metadata(&exe) {
            let mut permissions = metadata.permissions();
            permissions.set_mode(permissions.mode() | 0o111);
            let _ = fs::set_permissions(&exe, permissions);
        }
    }
    Ok(exe)
}


/// Ensures the selected GGUF model file exists under `root/models/`, downloading it with resume support if missing.
pub(crate) fn ensure_model(root: &Path, model: AiModel, cancel: &AtomicBool, mut on_progress: impl FnMut(String, u64, u64)) -> Result<PathBuf, AiError> {
    let dir = models_dir(root);
    let dest = model_path(root, model);
    if dest.is_file() && has_magic(&dest, b"GGUF").unwrap_or(false) {
        return Ok(dest);
    }
    if cancel.load(Ordering::Acquire) {
        return Err(AiError::Canceled);
    }
    fs::create_dir_all(&dir).map_err(|error| format!("cannot create {}: {error}", dir.display()))?;
    let label = format!("Downloading {}…", model.short_label());
    let mut phase_progress = |done: u64, total: u64| on_progress(label.clone(), done, total);
    download_file_resumable(model.download_url(), &dest, model.expected_size(), b"GGUF", cancel, &mut phase_progress)?;
    Ok(dest)
}


fn has_magic(path: &Path, magic: &[u8]) -> std::io::Result<bool> {
    let mut file = fs::File::open(path)?;
    let mut buffer = vec![0u8; magic.len()];
    let read = file.read(&mut buffer)?;
    Ok(read == magic.len() && buffer == magic)
}


fn part_path(dest: &Path) -> PathBuf {
    let mut name = dest.file_name().unwrap_or_default().to_os_string();
    name.push(".part");
    dest.with_file_name(name)
}


/// Streams `url` into `dest` via `<dest>.part` with HTTP `Range` resume, no fixed body size cap, magic-byte validation, and atomic rename.
pub(crate) fn download_file_resumable(
    url: &str,
    dest: &Path,
    expected_size: u64,
    magic_prefix: &[u8],
    cancel: &AtomicBool,
    on_progress: &mut dyn FnMut(u64, u64),
) -> Result<(), AiError> {
    if cancel.load(Ordering::Acquire) {
        return Err(AiError::Canceled);
    }
    let part = part_path(dest);
    let mut existing = fs::metadata(&part).map(|meta| meta.len()).unwrap_or(0);
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(DOWNLOAD_TIMEOUT))
        .user_agent(format!("kdiff4/{}", env!("CARGO_PKG_VERSION")))
        .build()
        .into();
    let mut request = agent.get(url);
    if existing > 0 {
        request = request.header("Range", format!("bytes={existing}-"));
    }
    let mut response = request.call().map_err(|error| format!("download failed: {error}"))?;
    let status = response.status().as_u16();
    let resuming = status == 206 && existing > 0;
    if !resuming && status != 200 {
        if status == 416 && existing > 0 && has_magic(&part, magic_prefix).unwrap_or(false) {
            fs::rename(&part, dest).map_err(|error| format!("cannot finalize {}: {error}", dest.display()))?;
            return Ok(());
        }
        return Err(AiError::Unavailable(format!("download failed with HTTP {status}")));
    }
    if !resuming {
        existing = 0;
    }
    let total = parse_total_size(&response, existing, expected_size);
    on_progress(existing, total);
    let mut file = if resuming {
        OpenOptions::new().create(true).append(true).open(&part)
    } else {
        fs::File::create(&part)
    }
    .map_err(|error| format!("cannot open {}: {error}", part.display()))?;
    // Stream directly with `as_reader()` so multi-GB GGUF files bypass ureq's default read limit.
    let mut reader = response.body_mut().as_reader();
    let mut buffer = vec![0u8; CHUNK_BYTES];
    let mut received = existing;
    let mut last_report = Instant::now();
    loop {
        if cancel.load(Ordering::Acquire) {
            let _ = file.flush();
            return Err(AiError::Canceled);
        }
        let read = reader.read(&mut buffer).map_err(|error| {
            let _ = file.flush();
            format!("download interrupted: {error}")
        })?;
        if read == 0 {
            break;
        }
        file.write_all(&buffer[..read]).map_err(|error| format!("cannot write {}: {error}", part.display()))?;
        received += read as u64;
        if last_report.elapsed() >= PROGRESS_INTERVAL {
            on_progress(received, total);
            last_report = Instant::now();
        }
    }
    file.flush().map_err(|error| format!("cannot flush {}: {error}", part.display()))?;
    drop(file);
    if received == 0 || (total > 0 && received < total) {
        return Err(AiError::Unavailable(format!("download incomplete: received {received} of {total} bytes")));
    }
    if !magic_prefix.is_empty() && !has_magic(&part, magic_prefix).unwrap_or(false) {
        let _ = fs::remove_file(&part);
        return Err(AiError::Unavailable("downloaded file has an unexpected format".to_string()));
    }
    on_progress(received, total.max(received));
    if dest.exists() {
        let _ = fs::remove_file(dest);
    }
    fs::rename(&part, dest).map_err(|error| format!("cannot finalize {}: {error}", dest.display()))?;
    Ok(())
}


fn parse_total_size(response: &ureq::http::Response<ureq::Body>, existing: u64, expected_size: u64) -> u64 {
    if let Some(range) = response.headers().get("content-range").and_then(|value| value.to_str().ok())
        && let Some(total) = range.rsplit('/').next().and_then(|total| total.parse::<u64>().ok())
    {
        return total;
    }
    if let Some(len) = response.body().content_length() {
        return existing + len;
    }
    expected_size
}


fn extract_archive(archive: &Path, dest: &Path) -> Result<(), AiError> {
    let tar = if cfg!(windows) {
        let system_tar = Path::new(r"C:\Windows\System32\tar.exe");
        if system_tar.exists() { system_tar } else { Path::new("tar") }
    } else {
        Path::new("tar")
    };
    let mut command = Command::new(tar);
    command.arg("-xf").arg(archive).arg("-C").arg(dest);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    let output = command
        .output()
        .map_err(|error| format!("cannot run tar to extract runtime: {error}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(AiError::Unavailable(format!("failed to extract runtime archive: {}", stderr.trim())));
    }
    Ok(())
}


/// A running local `llama-server` process bound strictly to `127.0.0.1`. Killed cleanly on `Drop`.
pub(crate) struct ManagedServer {
    child: Child,
    port: u16,
    stderr_tail: Arc<Mutex<VecDeque<String>>>,
}


impl ManagedServer {
    pub(crate) fn endpoint(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }

    pub(crate) fn is_alive(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }

    /// Starts `llama-server` on an ephemeral loopback port, trying GPU offload first and automatically falling back to CPU (`--n-gpu-layers 0`) if the GPU startup crashes.
    pub(crate) fn start(server_exe: &Path, model_file: &Path, cancel: &AtomicBool) -> Result<Self, AiError> {
        match start_with_gpu_layers(server_exe, model_file, "99", cancel) {
            Ok(server) => Ok(server),
            Err(error) if error == AiError::Canceled => Err(error),
            Err(gpu_error) => {
                log::warn!("ai: GPU startup failed ({gpu_error}); retrying with CPU");
                start_with_gpu_layers(server_exe, model_file, "0", cancel)
            }
        }
    }

    fn recent_stderr(&self) -> String {
        let tail = self.stderr_tail.lock().unwrap_or_else(PoisonError::into_inner);
        tail.iter().cloned().collect::<Vec<_>>().join(" | ")
    }
}


impl Drop for ManagedServer {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}


fn start_with_gpu_layers(server_exe: &Path, model_file: &Path, gpu_layers: &str, cancel: &AtomicBool) -> Result<ManagedServer, AiError> {
    if cancel.load(Ordering::Acquire) {
        return Err(AiError::Canceled);
    }
    let listener = TcpListener::bind("127.0.0.1:0").map_err(|error| format!("cannot allocate local port: {error}"))?;
    let port = listener.local_addr().map_err(|error| format!("cannot read local port: {error}"))?.port();
    drop(listener);
    let mut command = Command::new(server_exe);
    if let Some(parent) = server_exe.parent() {
        command.current_dir(parent);
    }
    command
        .arg("--model")
        .arg(model_file)
        .arg("--host")
        .arg("127.0.0.1")
        .arg("--port")
        .arg(port.to_string())
        .arg("--ctx-size")
        .arg(CTX_SIZE)
        .arg("--n-gpu-layers")
        .arg(gpu_layers)
        .arg("--no-webui")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    let mut child = command
        .spawn()
        .map_err(|error| format!("cannot start {}: {error}", server_exe.display()))?;
    let stderr_tail = Arc::new(Mutex::new(VecDeque::with_capacity(STDERR_LINE_LIMIT)));
    if let Some(stderr) = child.stderr.take() {
        let tail = stderr_tail.clone();
        let _ = thread::Builder::new().name("kdiff4-ai-log".to_string()).spawn(move || {
            for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                log::debug!("llama-server: {line}");
                let mut guard = tail.lock().unwrap_or_else(PoisonError::into_inner);
                if guard.len() >= STDERR_LINE_LIMIT {
                    guard.pop_front();
                }
                guard.push_back(line);
            }
        });
    }
    let mut server = ManagedServer { child, port, stderr_tail };
    wait_for_health(&mut server, cancel)?;
    Ok(server)
}


fn wait_for_health(server: &mut ManagedServer, cancel: &AtomicBool) -> Result<(), AiError> {
    let url = format!("{}/health", server.endpoint());
    let agent = loopback_agent(HEALTH_REQUEST_TIMEOUT, HEALTH_REQUEST_TIMEOUT);
    let deadline = Instant::now() + HEALTH_TIMEOUT;
    loop {
        if cancel.load(Ordering::Acquire) {
            return Err(AiError::Canceled);
        }
        match server.child.try_wait() {
            Ok(Some(status)) => {
                let tail = server.recent_stderr();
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
            let tail = server.recent_stderr();
            return Err(AiError::Unavailable(if tail.is_empty() {
                "timed out waiting for llama-server to load the model".to_string()
            } else {
                format!("timed out waiting for llama-server: {tail}")
            }));
        }
        thread::sleep(HEALTH_POLL_INTERVAL);
    }
}


#[cfg(test)]
mod tests {
    use std::net::TcpListener;

    use super::*;

    #[test]
    fn validates_only_loopback_urls() {
        assert_eq!(validate_loopback_url("http://127.0.0.1:8080/"), Ok("http://127.0.0.1:8080".to_string()));
        assert_eq!(validate_loopback_url("http://localhost:1234"), Ok("http://localhost:1234".to_string()));
        assert_eq!(validate_loopback_url("http://[::1]:8080"), Ok("http://[::1]:8080".to_string()));
        assert!(validate_loopback_url("https://api.openai.com").is_err());
        assert!(validate_loopback_url("http://example.com:8080").is_err());
        assert!(validate_loopback_url("http://192.168.1.5:8080").is_err());
        assert!(validate_loopback_url("http://localhost:x@example.com").is_err());
        assert!(validate_loopback_url("http://127.0.0.1@example.com/").is_err());
        assert!(validate_loopback_url("http://127.0.0.1\\@example.com/").is_err());
    }

    #[test]
    fn selects_matching_llama_asset_skipping_incomplete_and_cudart_releases() {
        let json = r#"[
            {"tag_name":"b9999","draft":false,"prerelease":false,"assets":[
                {"name":"cudart-llama-b9999-bin-win-cuda-x64.zip","size":100,"browser_download_url":"https://example.com/cudart.zip"}
            ]},
            {"tag_name":"b9998","draft":true,"prerelease":false,"assets":[
                {"name":"llama-b9998-bin-win-vulkan-x64.zip","size":200,"browser_download_url":"https://example.com/draft.zip"}
            ]},
            {"tag_name":"b9997","draft":false,"prerelease":false,"assets":[
                {"name":"llama-b9997-bin-win-cpu-x64.zip","size":300,"browser_download_url":"https://example.com/cpu.zip"},
                {"name":"llama-b9997-bin-win-vulkan-x64.zip","size":400,"browser_download_url":"https://example.com/vulkan.zip"}
            ]}
        ]"#;
        let selected = select_release_asset(json, &["-bin-win-vulkan-x64.zip", "-bin-win-cpu-x64.zip"]);
        assert_eq!(
            selected,
            Some(("llama-b9997-bin-win-vulkan-x64.zip".to_string(), "https://example.com/vulkan.zip".to_string(), 400))
        );
        let cpu_only = select_release_asset(json, &["-bin-missing.zip", "-bin-win-cpu-x64.zip"]);
        assert_eq!(
            cpu_only,
            Some(("llama-b9997-bin-win-cpu-x64.zip".to_string(), "https://example.com/cpu.zip".to_string(), 300))
        );
    }

    #[test]
    fn resumable_download_fetches_and_validates_magic() {
        let payload = b"GGUFtest-model-bytes-0123456789";
        let listener = TcpListener::bind("127.0.0.1:0").expect("Test: bind mock server");
        let addr = listener.local_addr().expect("Test: mock addr");
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("Test: accept");
            let mut request = Vec::new();
            let mut byte = [0u8; 1];
            while !request.ends_with(b"\r\n\r\n") && stream.read(&mut byte).unwrap_or(0) == 1 {
                request.push(byte[0]);
            }
            let text = String::from_utf8_lossy(&request);
            let start = text
                .lines()
                .find_map(|line| line.to_ascii_lowercase().strip_prefix("range: bytes=").map(str::to_string))
                .and_then(|rest| rest.split('-').next()?.parse::<usize>().ok())
                .unwrap_or(0);
            let slice = &payload[start..];
            let header = if start > 0 {
                format!("HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{}/{}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", payload.len() - 1, payload.len(), slice.len())
            } else {
                format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", slice.len())
            };
            stream.write_all(header.as_bytes()).expect("Test: write header");
            stream.write_all(slice).expect("Test: write body");
        });
        let dir = std::env::temp_dir().join(format!("kdiff4-ai-dl-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("Test: mkdir");
        let dest = dir.join("model.gguf");
        fs::write(part_path(&dest), &payload[..8]).expect("Test: seed partial");
        let cancel = AtomicBool::new(false);
        let mut seen = Vec::new();
        download_file_resumable(&format!("http://{addr}/model.gguf"), &dest, payload.len() as u64, b"GGUF", &cancel, &mut |done, total| seen.push((done, total)))
            .expect("Test: resume download succeeds");
        server.join().expect("Test: server joined");
        assert_eq!(fs::read(&dest).expect("Test: read dest"), payload);
        assert!(!part_path(&dest).exists());
        assert_eq!(seen.last(), Some(&(payload.len() as u64, payload.len() as u64)));
        let _ = fs::remove_dir_all(&dir);
    }
}
