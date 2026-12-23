use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use kdiff4_protocol::{Document, Labels, OpenFiles};


const COMPARE_CHUNK_SIZE: usize = 64 * 1024;
const MISSING_LABEL: &str = "Missing";


/// Walks `left` and `right`, pairs files by relative path, skips identical pairs, and returns every changed, added or deleted file in deterministic relative-path order with related C/C++ source/header pairs placed beside each other (source first, header second).
pub fn collect_pairs(left: &Path, right: &Path, labels: &Labels) -> Result<Vec<OpenFiles>, String> {
    let mut left_files = BTreeMap::new();
    let mut right_files = BTreeMap::new();
    collect_dir(left, &mut left_files)?;
    collect_dir(right, &mut right_files)?;

    let mut keys: Vec<Vec<OsString>> = left_files
        .keys()
        .chain(right_files.keys())
        .cloned()
        .collect();
    keys.sort();
    keys.dedup();

    let mut pairs = Vec::new();
    for key in keys {
        match (left_files.get(&key), right_files.get(&key)) {
            (Some(rel), Some(_)) => {
                let left_path = left.join(rel);
                let right_path = right.join(rel);
                if !files_equal(&left_path, &right_path)? {
                    pairs.push(OpenFiles {
                        a: left_path,
                        b: right_path,
                        c: None,
                        output: None,
                        labels: labels.clone(),
                        allow_missing: Vec::new(),
                    });
                }
            }
            (Some(rel), None) => {
                pairs.push(OpenFiles {
                    a: left.join(rel),
                    b: right.join(rel),
                    c: None,
                    output: None,
                    labels: Labels {
                        a: labels.a.clone(),
                        b: labels.b.clone().or_else(|| Some(MISSING_LABEL.to_string())),
                        c: labels.c.clone(),
                    },
                    allow_missing: vec![Document::B],
                });
            }
            (None, Some(rel)) => {
                pairs.push(OpenFiles {
                    a: left.join(rel),
                    b: right.join(rel),
                    c: None,
                    output: None,
                    labels: Labels {
                        a: labels.a.clone().or_else(|| Some(MISSING_LABEL.to_string())),
                        b: labels.b.clone(),
                        c: labels.c.clone(),
                    },
                    allow_missing: vec![Document::A],
                });
            }
            (None, None) => {}
        }
    }
    kdiff4_gui::order_open_files(&mut pairs);
    Ok(pairs)
}


fn collect_dir(root: &Path, out: &mut BTreeMap<Vec<OsString>, PathBuf>) -> Result<(), String> {
    let mut ancestors = Vec::new();
    if let Ok(canonical) = fs::canonicalize(root) {
        ancestors.push(canonical);
    }
    let mut components = Vec::new();
    walk(root, Path::new(""), &mut components, &mut ancestors, out)
}


fn walk(
    dir: &Path,
    relative: &Path,
    components: &mut Vec<OsString>,
    ancestors: &mut Vec<PathBuf>,
    out: &mut BTreeMap<Vec<OsString>, PathBuf>,
) -> Result<(), String> {
    let entries = fs::read_dir(dir).map_err(|error| format!("cannot read {}: {error}", dir.display()))?;
    for entry in entries {
        let entry = entry.map_err(|error| format!("cannot read entry in {}: {error}", dir.display()))?;
        let name = entry.file_name();
        let path = entry.path();
        let metadata = match fs::metadata(&path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound && fs::symlink_metadata(&path).is_ok() => {
                log::warn!("skipping broken symlink {}", path.display());
                continue;
            }
            Err(error) => return Err(format!("cannot inspect {}: {error}", path.display())),
        };
        let next_relative = if relative.as_os_str().is_empty() { PathBuf::from(&name) } else { relative.join(&name) };
        if metadata.is_dir() {
            if name == ".git" {
                continue;
            }
            let canonical = fs::canonicalize(&path).ok();
            if canonical.as_ref().is_some_and(|target| ancestors.contains(target)) {
                log::warn!("skipping cyclic directory symlink {}", path.display());
                continue;
            }
            components.push(name);
            if let Some(target) = canonical {
                ancestors.push(target);
                let result = walk(&path, &next_relative, components, ancestors, out);
                ancestors.pop();
                components.pop();
                result?;
            } else {
                let result = walk(&path, &next_relative, components, ancestors, out);
                components.pop();
                result?;
            }
        } else if metadata.is_file() {
            components.push(name);
            out.insert(components.clone(), next_relative);
            components.pop();
        }
    }
    Ok(())
}


fn files_equal(left: &Path, right: &Path) -> Result<bool, String> {
    let left_meta = fs::metadata(left).map_err(|error| format!("cannot inspect {}: {error}", left.display()))?;
    let right_meta = fs::metadata(right).map_err(|error| format!("cannot inspect {}: {error}", right.display()))?;
    if left_meta.len() != right_meta.len() {
        return Ok(false);
    }
    let mut left_file = File::open(left).map_err(|error| format!("cannot read {}: {error}", left.display()))?;
    let mut right_file = File::open(right).map_err(|error| format!("cannot read {}: {error}", right.display()))?;
    let mut left_buf = vec![0u8; COMPARE_CHUNK_SIZE];
    let mut right_buf = vec![0u8; COMPARE_CHUNK_SIZE];
    loop {
        let left_read = read_chunk(&mut left_file, &mut left_buf).map_err(|error| format!("cannot read {}: {error}", left.display()))?;
        let right_read = read_chunk(&mut right_file, &mut right_buf).map_err(|error| format!("cannot read {}: {error}", right.display()))?;
        if left_read != right_read || left_buf[..left_read] != right_buf[..right_read] {
            return Ok(false);
        }
        if left_read == 0 {
            return Ok(true);
        }
    }
}


fn read_chunk(file: &mut File, buf: &mut [u8]) -> io::Result<usize> {
    let mut filled = 0;
    while filled < buf.len() {
        match file.read(&mut buf[filled..]) {
            Ok(0) => break,
            Ok(count) => filled += count,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        }
    }
    Ok(filled)
}


#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::*;


    struct TempDir(PathBuf);


    impl TempDir {
        fn new(name: &str) -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let path = std::env::temp_dir().join(format!("kdiff4-dir-diff-{name}-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        fn write(&self, rel: &str, contents: &[u8]) -> PathBuf {
            let path = self.0.join(rel);
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent).unwrap();
            }
            fs::write(&path, contents).unwrap();
            path
        }
    }


    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }


    #[test]
    fn collects_changed_added_and_deleted_files_in_sorted_order_and_skips_identical_ones() {
        let dir = TempDir::new("mixed");
        let left = dir.0.join("left");
        let right = dir.0.join("right");
        fs::create_dir_all(&left).unwrap();
        fs::create_dir_all(&right).unwrap();

        dir.write("left/same.txt", b"unchanged\n");
        dir.write("right/same.txt", b"unchanged\n");
        dir.write("left/sub/mod.rs", b"fn a() {}\n");
        dir.write("right/sub/mod.rs", b"fn b() {}\n");
        dir.write("left/deleted.txt", b"gone\n");
        dir.write("right/added.txt", b"new\n");
        dir.write("left/.git/HEAD", b"ref: old\n");
        dir.write("right/.git/HEAD", b"ref: new\n");

        let pairs = collect_pairs(&left, &right, &Labels::default()).unwrap();
        assert_eq!(pairs.len(), 3);

        assert_eq!(pairs[0].a, left.join("added.txt"));
        assert_eq!(pairs[0].b, right.join("added.txt"));
        assert_eq!(pairs[0].allow_missing, [Document::A]);
        assert_eq!(pairs[0].labels.a.as_deref(), Some("Missing"));
        assert_eq!(pairs[0].labels.b, None);

        assert_eq!(pairs[1].a, left.join("deleted.txt"));
        assert_eq!(pairs[1].b, right.join("deleted.txt"));
        assert_eq!(pairs[1].allow_missing, [Document::B]);
        assert_eq!(pairs[1].labels.a, None);
        assert_eq!(pairs[1].labels.b.as_deref(), Some("Missing"));

        assert_eq!(pairs[2].a, left.join("sub").join("mod.rs"));
        assert_eq!(pairs[2].b, right.join("sub").join("mod.rs"));
        assert!(pairs[2].allow_missing.is_empty());
        assert_eq!(pairs[2].labels, Labels::default());
    }


    #[test]
    fn preserves_explicit_labels_even_for_missing_sides() {
        let dir = TempDir::new("labels");
        let left = dir.0.join("left");
        let right = dir.0.join("right");
        fs::create_dir_all(&left).unwrap();
        fs::create_dir_all(&right).unwrap();
        dir.write("right/only_right.txt", b"x");

        let labels = Labels { a: Some("Old".to_string()), b: Some("New".to_string()), c: None };
        let pairs = collect_pairs(&left, &right, &labels).unwrap();
        assert_eq!(pairs.len(), 1);
        assert_eq!(pairs[0].labels, labels);
        assert_eq!(pairs[0].allow_missing, [Document::A]);
    }


    #[test]
    fn identical_and_empty_directories_return_no_pairs() {
        let dir = TempDir::new("identical");
        let left = dir.0.join("left");
        let right = dir.0.join("right");
        fs::create_dir_all(&left).unwrap();
        fs::create_dir_all(&right).unwrap();
        assert!(collect_pairs(&left, &right, &Labels::default()).unwrap().is_empty());

        let payload = vec![b'x'; COMPARE_CHUNK_SIZE * 2 + 17];
        dir.write("left/big.bin", &payload);
        dir.write("right/big.bin", &payload);
        assert!(collect_pairs(&left, &right, &Labels::default()).unwrap().is_empty());

        let mut modified = payload;
        modified[COMPARE_CHUNK_SIZE + 5] = b'y';
        dir.write("right/big.bin", &modified);
        assert_eq!(collect_pairs(&left, &right, &Labels::default()).unwrap().len(), 1);
    }


    #[test]
    fn follows_file_symlinks_when_supported() {
        let dir = TempDir::new("symlinks");
        let left = dir.0.join("left");
        let right = dir.0.join("right");
        fs::create_dir_all(&left).unwrap();
        fs::create_dir_all(&right).unwrap();
        dir.write("left/a.txt", b"old\n");
        let target = dir.write("work/a.txt", b"new\n");
        let link = right.join("a.txt");
        #[cfg(unix)]
        let linked = std::os::unix::fs::symlink(&target, &link);
        #[cfg(windows)]
        let linked = std::os::windows::fs::symlink_file(&target, &link);
        if linked.is_err() {
            return;
        }
        let pairs = collect_pairs(&left, &right, &Labels::default()).unwrap();
        assert_eq!(pairs.len(), 1);
        assert_eq!(pairs[0].a, left.join("a.txt"));
        assert_eq!(pairs[0].b, link);
    }


    #[test]
    fn orders_related_source_and_header_pairs_beside_each_other_with_source_first() {
        let dir = TempDir::new("source_header_order");
        let left = dir.0.join("left");
        let right = dir.0.join("right");
        fs::create_dir_all(&left).unwrap();
        fs::create_dir_all(&right).unwrap();

        for rel in [
            "a.c",
            "a.cmake",
            "a.h",
            "b.h",
            "b.mm",
            "include/header_only.h",
            "include/widget.h",
            "src/main.cpp",
            "src/widget.cpp",
        ] {
            dir.write(&format!("left/{rel}"), b"old\n");
            dir.write(&format!("right/{rel}"), b"new\n");
        }

        let pairs = collect_pairs(&left, &right, &Labels::default()).unwrap();
        let relative: Vec<String> = pairs
            .iter()
            .map(|pair| pair.a.strip_prefix(&left).unwrap().to_string_lossy().replace('\\', "/"))
            .collect();
        assert_eq!(relative, [
            "a.c",
            "a.h",
            "a.cmake",
            "b.mm",
            "b.h",
            "include/header_only.h",
            "src/main.cpp",
            "src/widget.cpp",
            "include/widget.h",
        ]);
    }
}
