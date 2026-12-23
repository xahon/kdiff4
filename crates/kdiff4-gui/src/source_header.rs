use std::cmp::Reverse;
use std::path::{Component, Path, PathBuf};

use kdiff4_protocol::OpenFiles;


/// Endings that editors, patch tools and merge tools append to a file name; ignored when classifying source/header pairs.
const BACKUP_SUFFIXES: &[&str] = &["orig", "bak", "old", "new", "tmp", "rej"];
const SOURCE_EXTENSIONS: &[&str] = &["cpp", "cc", "cxx", "c++", "c", "cu", "mm", "m"];
const HEADER_EXTENSIONS: &[&str] = &["h", "hpp", "hh", "hxx", "h++", "cuh"];


#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileKind {
    Source,
    Header,
}


#[derive(Debug, Clone, PartialEq, Eq)]
struct ClassifiedPath {
    kind: FileKind,
    stem: String,
    stem_lower: String,
    extension: String,
    ext_priority: usize,
    dirs: Vec<String>,
}


#[derive(Debug, Clone, PartialEq, Eq)]
struct ClassifiedCandidate {
    path: ClassifiedPath,
    is_primary: bool,
}


#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct PairScore {
    primary_rank: u8,
    same_dir: bool,
    unmatched: Reverse<usize>,
    matched: usize,
    suffix: usize,
    exact_stem_case: bool,
    style_match: bool,
    ext_priority: Reverse<usize>,
}


/// Returns the comparison paths of `files` in priority order: output (D) when present, then A, B and C.
pub fn open_files_paths(files: &OpenFiles) -> Vec<PathBuf> {
    let mut paths = Vec::with_capacity(4);
    if let Some(output) = &files.output {
        paths.push(output.clone());
    }
    paths.push(files.a.clone());
    paths.push(files.b.clone());
    if let Some(c) = &files.c {
        paths.push(c.clone());
    }
    paths
}


/// Finds the paired C/C++ source or header tab for `target_id` among `tabs`, returning `(partner_tab_id, target_kind)`.
pub fn find_partner(tabs: &[(usize, Vec<PathBuf>)], target_id: usize) -> Option<(usize, FileKind)> {
    let items: Vec<&[PathBuf]> = tabs.iter().map(|(_, paths)| paths.as_slice()).collect();
    let (kinds, partners) = pair_items(&items);
    let index = tabs.iter().position(|(id, _)| *id == target_id)?;
    partners[index].map(|partner| {
        (tabs[partner].0, kinds[index].expect("SourceHeader: paired tab has a file kind"))
    })
}


/// Reorders `files` so paired C/C++ sources and headers sit beside each other (source first, header second), keeping relative order otherwise.
pub fn order_open_files(files: &mut Vec<OpenFiles>) {
    if files.len() < 2 {
        return;
    }
    let path_lists: Vec<Vec<PathBuf>> = files.iter().map(open_files_paths).collect();
    let items: Vec<&[PathBuf]> = path_lists.iter().map(Vec::as_slice).collect();
    let (kinds, partners) = pair_items(&items);
    let mut ordered = Vec::with_capacity(files.len());
    for index in 0..files.len() {
        if kinds[index] == Some(FileKind::Header) && partners[index].is_some() {
            continue;
        }
        ordered.push(index);
        if kinds[index] == Some(FileKind::Source)
            && let Some(header_index) = partners[index]
        {
            ordered.push(header_index);
        }
    }
    let mut slots: Vec<Option<OpenFiles>> = files.drain(..).map(Some).collect();
    for index in ordered {
        files.push(slots[index].take().expect("SourceHeader: each file is emitted once"));
    }
}


fn pair_items(items: &[&[PathBuf]]) -> (Vec<Option<FileKind>>, Vec<Option<usize>>) {
    let mut kinds = Vec::with_capacity(items.len());
    let mut candidates_per_item = Vec::with_capacity(items.len());
    for paths in items {
        let item_kind = paths.iter().find_map(|path| classify_path(path).map(|classified| classified.kind));
        let candidates: Vec<ClassifiedCandidate> = match item_kind {
            Some(kind) => paths
                .iter()
                .enumerate()
                .filter_map(|(index, path)| {
                    let classified = classify_path(path)?;
                    (classified.kind == kind).then_some(ClassifiedCandidate { path: classified, is_primary: index == 0 })
                })
                .collect(),
            None => Vec::new(),
        };
        kinds.push(item_kind);
        candidates_per_item.push(candidates);
    }

    let mut edges: Vec<(Reverse<PairScore>, usize, usize)> = Vec::new();
    for s_idx in 0..items.len() {
        if kinds[s_idx] != Some(FileKind::Source) {
            continue;
        }
        for h_idx in 0..items.len() {
            if kinds[h_idx] != Some(FileKind::Header) {
                continue;
            }
            let mut best: Option<PairScore> = None;
            for source in &candidates_per_item[s_idx] {
                for header in &candidates_per_item[h_idx] {
                    if let Some(score) = pair_score(source, header) {
                        best = Some(best.map_or(score, |current| current.max(score)));
                    }
                }
            }
            if let Some(score) = best {
                edges.push((Reverse(score), s_idx, h_idx));
            }
        }
    }
    edges.sort();

    let mut partners = vec![None; items.len()];
    for (_, s_idx, h_idx) in edges {
        if partners[s_idx].is_none() && partners[h_idx].is_none() {
            partners[s_idx] = Some(h_idx);
            partners[h_idx] = Some(s_idx);
        }
    }
    (kinds, partners)
}


fn pair_score(source: &ClassifiedCandidate, header: &ClassifiedCandidate) -> Option<PairScore> {
    if source.path.stem_lower != header.path.stem_lower {
        return None;
    }
    let primary_rank = u8::from(source.is_primary) + u8::from(header.is_primary);
    let same_dir = source.path.dirs == header.path.dirs;
    let prefix = source
        .path
        .dirs
        .iter()
        .zip(header.path.dirs.iter())
        .take_while(|(left, right)| left == right)
        .count();
    let suffix = source.path.dirs[prefix..]
        .iter()
        .rev()
        .zip(header.path.dirs[prefix..].iter().rev())
        .take_while(|(left, right)| left == right)
        .count();
    let matched = prefix + suffix;
    let unmatched = (source.path.dirs.len() - matched) + (header.path.dirs.len() - matched);
    let exact_stem_case = source.path.stem == header.path.stem;
    let style_match = matches!(
        (source.path.extension.as_str(), header.path.extension.as_str()),
        ("cpp", "hpp") | ("cc", "hh") | ("cxx", "hxx") | ("c++", "h++") | ("c", "h") | ("cu", "cuh") | ("m" | "mm", "h")
    );
    let ext_priority = source.path.ext_priority + header.path.ext_priority;
    Some(PairScore {
        primary_rank,
        same_dir,
        unmatched: Reverse(unmatched),
        matched,
        suffix,
        exact_stem_case,
        style_match,
        ext_priority: Reverse(ext_priority),
    })
}


fn classify_path(path: &Path) -> Option<ClassifiedPath> {
    let mut name = path.file_name()?.to_str()?;
    let (kind, stem, extension, ext_priority) = loop {
        let (stem, extension) = name.rsplit_once('.')?;
        if stem.is_empty() {
            return None;
        }
        let lower = extension.to_ascii_lowercase();
        if let Some(priority) = SOURCE_EXTENSIONS.iter().position(|candidate| *candidate == lower.as_str()) {
            break (FileKind::Source, stem, lower, priority);
        }
        if let Some(priority) = HEADER_EXTENSIONS.iter().position(|candidate| *candidate == lower.as_str()) {
            break (FileKind::Header, stem, lower, priority);
        }
        if BACKUP_SUFFIXES.contains(&lower.as_str()) {
            name = stem;
            continue;
        }
        return None;
    };
    Some(ClassifiedPath {
        kind,
        stem: stem.to_string(),
        stem_lower: stem.to_ascii_lowercase(),
        extension,
        ext_priority,
        dirs: normalized_dir_components(path),
    })
}


fn normalized_dir_components(path: &Path) -> Vec<String> {
    let Some(parent) = path.parent() else {
        return Vec::new();
    };
    let mut out: Vec<String> = Vec::new();
    for component in parent.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if out.last().is_some_and(|last| last != ".." && last != "/") {
                    out.pop();
                } else if out.last().is_none_or(|last| last != "/") {
                    out.push("..".to_string());
                }
            }
            Component::RootDir => out.push("/".to_string()),
            Component::Prefix(prefix) => out.push(prefix.as_os_str().to_string_lossy().to_ascii_lowercase()),
            Component::Normal(segment) => out.push(segment.to_string_lossy().to_ascii_lowercase()),
        }
    }
    out
}


#[cfg(test)]
mod tests {
    use kdiff4_protocol::Labels;

    use super::*;


    fn file(a: &str, b: &str) -> OpenFiles {
        OpenFiles { a: PathBuf::from(a), b: PathBuf::from(b), c: None, output: None, labels: Labels::default(), allow_missing: Vec::new() }
    }


    fn tab(id: usize, paths: &[&str]) -> (usize, Vec<PathBuf>) {
        (id, paths.iter().map(PathBuf::from).collect())
    }


    fn names(files: &[OpenFiles]) -> Vec<String> {
        files.iter().map(|entry| entry.a.to_string_lossy().replace('\\', "/")).collect()
    }


    #[test]
    fn classifies_all_supported_extensions_and_skips_backups_dotfiles_and_other_files() {
        for ext in SOURCE_EXTENSIONS {
            let path = format!("src/foo.{ext}");
            let classified = classify_path(Path::new(&path)).unwrap();
            assert_eq!(classified.kind, FileKind::Source, "{path}");
            assert_eq!(classified.stem, "foo");
        }
        for ext in HEADER_EXTENSIONS {
            let path = format!("include/foo.{ext}");
            let classified = classify_path(Path::new(&path)).unwrap();
            assert_eq!(classified.kind, FileKind::Header, "{path}");
            assert_eq!(classified.stem, "foo");
        }
        assert_eq!(classify_path(Path::new("src/FOO.CPP")).unwrap().kind, FileKind::Source);
        assert_eq!(classify_path(Path::new("src/FOO.HPP")).unwrap().kind, FileKind::Header);
        assert_eq!(classify_path(Path::new("src/foo.cpp.orig")).unwrap().kind, FileKind::Source);
        assert_eq!(classify_path(Path::new("include/foo.h.bak.orig")).unwrap().kind, FileKind::Header);
        assert!(classify_path(Path::new(".cpp")).is_none());
        assert!(classify_path(Path::new(".h")).is_none());
        assert!(classify_path(Path::new("notes.txt")).is_none());
        assert!(classify_path(Path::new("src/main.rs")).is_none());
        assert!(classify_path(Path::new("src/foo.orig")).is_none());
    }


    #[test]
    fn normalizes_curdir_and_parent_dir_segments() {
        let left = classify_path(Path::new("repo/src/./sub/../foo.cpp")).unwrap();
        let right = classify_path(Path::new("repo/src/foo.h")).unwrap();
        assert_eq!(left.dirs, right.dirs);
        assert_eq!(left.stem_lower, "foo");
        assert_eq!(classify_path(Path::new("../src/foo.cpp")).unwrap().dirs, ["..", "src"]);
    }


    #[test]
    fn pairs_same_dir_split_dirs_private_public_and_nested_include_layouts() {
        let tabs = vec![
            tab(0, &["dir/widget.cpp"]),
            tab(1, &["dir/widget.h"]),
            tab(2, &["src/net/client.cpp"]),
            tab(3, &["include/mylib/net/client.h"]),
            tab(4, &["Private/engine.cpp"]),
            tab(5, &["Public/engine.h"]),
        ];
        assert_eq!(find_partner(&tabs, 0), Some((1, FileKind::Source)));
        assert_eq!(find_partner(&tabs, 1), Some((0, FileKind::Header)));
        assert_eq!(find_partner(&tabs, 2), Some((3, FileKind::Source)));
        assert_eq!(find_partner(&tabs, 3), Some((2, FileKind::Header)));
        assert_eq!(find_partner(&tabs, 4), Some((5, FileKind::Source)));
        assert_eq!(find_partner(&tabs, 5), Some((4, FileKind::Header)));
    }


    #[test]
    fn disambiguates_multi_module_and_nested_directories_by_path_affinity() {
        let modules = vec![
            tab(10, &["mod_a/widget.cpp"]),
            tab(11, &["mod_b/widget.cpp"]),
            tab(12, &["mod_a/widget.h"]),
            tab(13, &["mod_b/widget.h"]),
        ];
        assert_eq!(find_partner(&modules, 10), Some((12, FileKind::Source)));
        assert_eq!(find_partner(&modules, 11), Some((13, FileKind::Source)));

        let split = vec![
            tab(0, &["src/net/socket.cpp"]),
            tab(1, &["src/fs/socket.cpp"]),
            tab(2, &["include/net/socket.h"]),
            tab(3, &["include/fs/socket.h"]),
        ];
        assert_eq!(find_partner(&split, 0), Some((2, FileKind::Source)));
        assert_eq!(find_partner(&split, 1), Some((3, FileKind::Source)));

        let asymmetric = vec![
            tab(0, &["mod_a/src/ui/widget.cpp"]),
            tab(1, &["mod_a/include/widget.h"]),
            tab(2, &["mod_b/include/ui/widget.h"]),
        ];
        assert_eq!(find_partner(&asymmetric, 0), Some((1, FileKind::Source)));
        assert_eq!(find_partner(&asymmetric, 2), None);
    }


    #[test]
    fn pairing_is_strictly_one_to_one_and_prefers_style_matching_companions() {
        let extra = vec![
            tab(0, &["mod_a/utils.cpp"]),
            tab(1, &["mod_a/utils.h"]),
            tab(2, &["mod_b/utils.cpp"]),
        ];
        assert_eq!(find_partner(&extra, 0), Some((1, FileKind::Source)));
        assert_eq!(find_partner(&extra, 1), Some((0, FileKind::Header)));
        assert_eq!(find_partner(&extra, 2), None);

        let styles = vec![
            tab(0, &["dir/api.c"]),
            tab(1, &["dir/api.cpp"]),
            tab(2, &["dir/api.h"]),
            tab(3, &["dir/api.hpp"]),
        ];
        assert_eq!(find_partner(&styles, 0), Some((2, FileKind::Source)));
        assert_eq!(find_partner(&styles, 1), Some((3, FileKind::Source)));
    }


    #[test]
    fn uses_output_and_secondary_paths_for_mergetool_and_difftool_tabs() {
        let merge_source = OpenFiles {
            a: PathBuf::from("/tmp/foo_BASE_1.cpp"),
            b: PathBuf::from("/tmp/foo_LOCAL_2.cpp"),
            c: Some(PathBuf::from("/tmp/foo_REMOTE_3.cpp")),
            output: Some(PathBuf::from("repo/src/foo.cpp")),
            labels: Labels::default(),
            allow_missing: Vec::new(),
        };
        let merge_header = OpenFiles {
            a: PathBuf::from("/tmp/foo_BASE_4.h"),
            b: PathBuf::from("/tmp/foo_LOCAL_5.h"),
            c: Some(PathBuf::from("/tmp/foo_REMOTE_6.h")),
            output: Some(PathBuf::from("repo/src/foo.h")),
            labels: Labels::default(),
            allow_missing: Vec::new(),
        };
        let diff_source = file("/tmp/abc_bar.cpp", "repo/src/bar.cpp");
        let diff_header = file("/tmp/def_bar.h", "repo/src/bar.h");
        let tabs = vec![
            (0, open_files_paths(&merge_source)),
            (1, open_files_paths(&merge_header)),
            (2, open_files_paths(&diff_source)),
            (3, open_files_paths(&diff_header)),
        ];
        assert_eq!(find_partner(&tabs, 0), Some((1, FileKind::Source)));
        assert_eq!(find_partner(&tabs, 1), Some((0, FileKind::Header)));
        assert_eq!(find_partner(&tabs, 2), Some((3, FileKind::Source)));
        assert_eq!(find_partner(&tabs, 3), Some((2, FileKind::Header)));
    }


    #[test]
    fn orders_open_files_with_source_first_and_is_idempotent() {
        let mut files = vec![
            file("a.c", "b/a.c"),
            file("a.cmake", "b/a.cmake"),
            file("a.h", "b/a.h"),
            file("b.h", "b/b.h"),
            file("b.mm", "b/b.mm"),
            file("include/header_only.h", "b/include/header_only.h"),
            file("include/widget.h", "b/include/widget.h"),
            file("notes.txt", "b/notes.txt"),
            file("src/main.cpp", "b/src/main.cpp"),
            file("src/widget.cpp", "b/src/widget.cpp"),
        ];
        order_open_files(&mut files);
        let expected = vec![
            "a.c",
            "a.h",
            "a.cmake",
            "b.mm",
            "b.h",
            "include/header_only.h",
            "notes.txt",
            "src/main.cpp",
            "src/widget.cpp",
            "include/widget.h",
        ];
        assert_eq!(names(&files), expected);
        order_open_files(&mut files);
        assert_eq!(names(&files), expected);
    }
}
