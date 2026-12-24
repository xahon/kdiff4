use std::fs;
use std::path::{Path, PathBuf};


/// A folder for one test, deleted when the test ends.
pub(super) struct TestDir(PathBuf);


impl TestDir {
    pub(super) fn new(name: &str) -> Self {
        let path = std::env::temp_dir().join(format!("kdiff4-ai-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("Test: create folder");
        Self(path)
    }

    pub(super) fn path(&self) -> &Path {
        &self.0
    }
}


impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
