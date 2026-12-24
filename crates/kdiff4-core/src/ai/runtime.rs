use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

use kdiff4_protocol::AiModel;

use super::AiError;
use super::download::{DownloadStep, InstallLock, RemoteFile, download};
use super::server::{background_command, server_executable_name};

const AI_DIR_ENV: &str = "KDIFF4_AI_DIR";
/// The llama.cpp build Kdiff4 is tested with. The archives below belong to it.
const RUNTIME_BUILD: &str = "b13368";
const RUNTIME_RELEASES_URL: &str = "https://github.com/ggml-org/llama.cpp/releases/download";


struct RuntimeArchive {
    name: &'static str,
    size: u64,
    sha256: &'static str,
}


pub(super) fn ai_root_dir() -> PathBuf {
    if let Some(override_dir) = std::env::var_os(AI_DIR_ENV).filter(|value| !value.is_empty()) {
        return PathBuf::from(override_dir);
    }
    dirs::data_local_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join("kdiff4")
        .join("ai")
}


fn runtime_dir(root: &Path) -> PathBuf {
    root.join("runtime").join(RUNTIME_BUILD)
}


pub(super) fn models_dir(root: &Path) -> PathBuf {
    root.join("models")
}


/// Where the running servers are noted, see `server::stop_abandoned_servers`.
pub(super) fn server_records_dir(root: &Path) -> PathBuf {
    root.join("servers")
}


fn model_path(root: &Path, model: AiModel) -> PathBuf {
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


/// The prebuilt runtime for this computer. It uses Vulkan where that exists and the CPU otherwise.
fn runtime_archive() -> Result<RuntimeArchive, AiError> {
    let (name, size, sha256) = match (std::env::consts::OS, std::env::consts::ARCH) {
        ("windows", "x86_64") => ("llama-b13368-bin-win-vulkan-x64.zip", 30_696_248, "77549767d85ad0fa04d8c5823394baad7b24ee032e2f444b065c65d51e125a07"),
        ("windows", "aarch64") => ("llama-b13368-bin-win-vulkan-arm64.zip", 18_888_251, "2ec662c8493b390b331fd7ac5162a7841f8c41555422f30767326817c0947400"),
        ("linux", "x86_64") => ("llama-b13368-bin-ubuntu-vulkan-x64.tar.gz", 29_003_767, "cf3808175fe69d93f2b5283a9585638603cb61a7b4e6bb7e03fc2f8994ebddd5"),
        ("linux", "aarch64") => ("llama-b13368-bin-ubuntu-vulkan-arm64.tar.gz", 24_392_530, "fc115b1915440b027e787cbeb323afca71c79f461ac3e264f0df744b0c4f31be"),
        ("macos", "aarch64") => ("llama-b13368-bin-macos-arm64.tar.gz", 17_629_551, "615d610946ca893197d29d6fe4fced29db4a65aafc06c6883617902cdf8b066c"),
        (os, arch) => return Err(AiError::Unavailable(format!("there is no prebuilt local AI runtime for {os} on {arch}"))),
    };
    Ok(RuntimeArchive { name, size, sha256 })
}


/// Recursively searches `dir` up to depth 3 for `llama-server(.exe)`.
fn find_llama_server(dir: &Path) -> Option<PathBuf> {
    find_named(dir, &server_executable_name(), 0)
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


/// The model file, if it is completely downloaded. Its checksum was checked back then.
fn installed_model(root: &Path, model: AiModel) -> Option<PathBuf> {
    let path = model_path(root, model);
    is_complete(&path, model.expected_size()).then_some(path)
}


fn is_complete(path: &Path, size: u64) -> bool {
    fs::metadata(path).is_ok_and(|metadata| metadata.is_file() && metadata.len() == size)
}


/// Succeeds if `model` can be loaded without downloading anything; otherwise the error says what has to be downloaded.
pub(super) fn check_installed(root: &Path, model: AiModel) -> Result<(), AiError> {
    let mut missing = Vec::new();
    if find_llama_server(&runtime_dir(root)).is_none() {
        let archive = runtime_archive()?;
        missing.push(format!("the llama.cpp {RUNTIME_BUILD} server, {:.0} MB from github.com", archive.size as f64 / 1e6));
    }
    if installed_model(root, model).is_none() {
        missing.push(format!("the {} model, {:.1} GB from huggingface.co", model.display_name(), model.expected_size() as f64 / 1e9));
    }
    if missing.is_empty() {
        return Ok(());
    }
    Err(AiError::DownloadNeeded(format!("Local AI has to download {} first. The files are kept in {}.", missing.join(" and "), root.display())))
}


/// Ensures the private `llama-server` binary is installed under `root/runtime/`, downloading and extracting it if missing.
pub(super) fn ensure_runtime(root: &Path, cancel: &AtomicBool, on_progress: &dyn Fn(String, u64, u64)) -> Result<PathBuf, AiError> {
    let dir = runtime_dir(root);
    if let Some(exe) = find_llama_server(&dir) {
        return Ok(exe);
    }
    let archive = runtime_archive()?;
    let parent = root.join("runtime");
    let _lock = lock_folder(&parent, cancel, on_progress)?;
    if let Some(exe) = find_llama_server(&dir) {
        return Ok(exe);
    }
    let url = format!("{RUNTIME_RELEASES_URL}/{RUNTIME_BUILD}/{}", archive.name);
    let archive_path = parent.join(archive.name);
    let remote = RemoteFile { url: &url, size: archive.size, sha256: archive.sha256 };
    download(&remote, &archive_path, cancel, &mut |step, done, total| on_progress(step_label(step, "runtime"), done, total))?;
    on_progress("Extracting runtime…".to_string(), 0, 0);
    let installed = install_archive(&archive_path, &dir);
    let _ = fs::remove_file(&archive_path);
    installed
}


/// Extracts `archive` beside `dir` and renames the result to `dir`, so that `dir` is never half filled.
fn install_archive(archive: &Path, dir: &Path) -> Result<PathBuf, AiError> {
    let unpacked = dir.with_extension("unpacked");
    let _ = fs::remove_dir_all(&unpacked);
    let _ = fs::remove_dir_all(dir);
    fs::create_dir_all(&unpacked).map_err(|error| format!("cannot create {}: {error}", unpacked.display()))?;
    let extracted = extract_archive(archive, &unpacked).and_then(|()| {
        find_llama_server(&unpacked).ok_or_else(|| AiError::Unavailable(format!("the runtime archive does not contain {}", server_executable_name())))?;
        fs::rename(&unpacked, dir).map_err(|error| AiError::Unavailable(format!("cannot create {}: {error}", dir.display())))
    });
    if let Err(error) = extracted {
        let _ = fs::remove_dir_all(&unpacked);
        return Err(error);
    }
    find_llama_server(dir).ok_or_else(|| AiError::Unavailable("the installed local AI runtime disappeared".to_string()))
}


/// Ensures the selected GGUF model file exists under `root/models/`, downloading it with resume support if missing.
pub(super) fn ensure_model(root: &Path, model: AiModel, cancel: &AtomicBool, on_progress: &dyn Fn(String, u64, u64)) -> Result<PathBuf, AiError> {
    if let Some(path) = installed_model(root, model) {
        return Ok(path);
    }
    let _lock = lock_folder(&models_dir(root), cancel, on_progress)?;
    if let Some(path) = installed_model(root, model) {
        return Ok(path);
    }
    let path = model_path(root, model);
    let remote = RemoteFile { url: model.download_url(), size: model.expected_size(), sha256: model.sha256() };
    download(&remote, &path, cancel, &mut |step, done, total| on_progress(step_label(step, model.short_label()), done, total))?;
    Ok(path)
}


fn lock_folder(dir: &Path, cancel: &AtomicBool, on_progress: &dyn Fn(String, u64, u64)) -> Result<InstallLock, AiError> {
    fs::create_dir_all(dir).map_err(|error| format!("cannot create {}: {error}", dir.display()))?;
    InstallLock::acquire(&dir.join("install.lock"), cancel, || on_progress("Waiting for another Kdiff4 window to finish downloading…".to_string(), 0, 0))
}


fn step_label(step: DownloadStep, what: &str) -> String {
    match step {
        DownloadStep::Downloading => format!("Downloading {what}…"),
        DownloadStep::Checking => format!("Checking {what}…"),
    }
}


fn extract_archive(archive: &Path, dest: &Path) -> Result<(), AiError> {
    let tar = if cfg!(windows) {
        let system_tar = Path::new(r"C:\Windows\System32\tar.exe");
        if system_tar.exists() { system_tar } else { Path::new("tar") }
    } else {
        Path::new("tar")
    };
    let output = background_command(tar)
        .arg("-xf")
        .arg(archive)
        .arg("-C")
        .arg(dest)
        .output()
        .map_err(|error| format!("cannot run tar to extract runtime: {error}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(AiError::Unavailable(format!("failed to extract runtime archive: {}", stderr.trim())));
    }
    Ok(())
}


#[cfg(test)]
mod tests {
    use super::super::test_dir::TestDir;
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
    fn the_pinned_runtime_archive_belongs_to_the_pinned_build() {
        let Ok(archive) = runtime_archive() else { return };
        assert!(archive.name.starts_with(&format!("llama-{RUNTIME_BUILD}-bin-")), "{}", archive.name);
        assert_eq!(archive.sha256.len(), 64);
    }

    #[test]
    fn missing_files_are_named_with_their_size_and_source() {
        let dir = TestDir::new("runtime-missing");
        if runtime_archive().is_err() {
            return;
        }
        let Err(AiError::DownloadNeeded(message)) = check_installed(dir.path(), AiModel::Qwen7B) else { panic!("Test: nothing is installed") };
        assert!(message.contains("github.com") && message.contains("Qwen2.5-Coder 7B model, 4.7 GB from huggingface.co"), "{message}");

        fs::create_dir_all(runtime_dir(dir.path())).expect("Test: runtime folder");
        fs::write(runtime_dir(dir.path()).join(server_executable_name()), "").expect("Test: fake server");
        fs::create_dir_all(models_dir(dir.path())).expect("Test: models folder");
        fs::write(model_path(dir.path(), AiModel::Qwen7B), "GGUF").expect("Test: incomplete model");
        let Err(AiError::DownloadNeeded(message)) = check_installed(dir.path(), AiModel::Qwen7B) else { panic!("Test: the model is incomplete") };
        assert!(!message.contains("github.com") && message.contains("huggingface.co"), "{message}");

        let model = model_path(dir.path(), AiModel::Qwen7B);
        assert!(is_complete(&model, 4) && !is_complete(&model, 5));
    }

    #[test]
    fn a_broken_archive_leaves_no_runtime_behind() {
        let dir = TestDir::new("runtime-broken");
        let archive = dir.path().join("runtime.zip");
        fs::write(&archive, "not an archive").expect("Test: broken archive");
        let target = dir.path().join(RUNTIME_BUILD);
        assert!(install_archive(&archive, &target).is_err());
        assert_eq!(fs::read_dir(dir.path()).expect("Test: list").count(), 1);
    }

    #[test]
    fn an_archive_is_installed_as_a_whole() {
        let dir = TestDir::new("runtime-install");
        let content = dir.path().join("llama-build");
        fs::create_dir_all(&content).expect("Test: folder");
        fs::write(content.join(server_executable_name()), "server").expect("Test: fake server");
        let archive = dir.path().join("runtime.tar");
        let packed = background_command("tar").arg("-cf").arg("runtime.tar").arg("llama-build").current_dir(dir.path()).status().expect("Test: run tar");
        assert!(packed.success());
        let target = dir.path().join(RUNTIME_BUILD);
        let exe = install_archive(&archive, &target).expect("Test: installs");
        assert_eq!(exe, target.join("llama-build").join(server_executable_name()));
        assert!(!dir.path().join("b13368.unpacked").exists());
    }
}
