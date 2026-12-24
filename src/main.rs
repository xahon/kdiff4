#![windows_subsystem = "windows"]

mod console;
mod dir_diff;
mod instance;
mod interrupt;
mod logging;

use std::cell::Cell;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::mpsc;

use anyhow::Context;
use clap::Parser;
use clap::builder::{OsStringValueParser, TypedValueParser};
use kdiff4_gui::{LaunchEvent, OpenDocument, RestartRequest, clean_path};
use kdiff4_protocol::{Client, Document, Labels, OpenFiles};

/// Compares and merges two or three text files, or compares two directories tab by tab.
#[derive(Debug, Parser)]
#[command(name = "kdiff4", version, about)]
struct Cli {
    /// Input files or directories: A B C (3-way), or A B (2-way). With --base, these are B and C.
    #[arg(value_name = "FILE", value_parser = OsStringValueParser::new().map(PathBuf::from))]
    files: Vec<PathBuf>,
    /// The base file, A; the positional files then become B and C.
    #[arg(short = 'b', long = "base", value_name = "FILE", value_parser = OsStringValueParser::new().map(PathBuf::from))]
    base: Option<PathBuf>,
    /// The merge output, D. Without it a 3-way merge keeps D in memory until it is saved.
    #[arg(short = 'o', long = "output", visible_alias = "out", value_name = "FILE", value_parser = OsStringValueParser::new().map(PathBuf::from))]
    output: Option<PathBuf>,
    /// Display label of A.
    #[arg(long = "L1", value_name = "LABEL")]
    label_a: Option<String>,
    /// Display label of B.
    #[arg(long = "L2", value_name = "LABEL")]
    label_b: Option<String>,
    /// Display label of C.
    #[arg(long = "L3", value_name = "LABEL")]
    label_c: Option<String>,
    /// Label for the next input that has no --L1/--L2/--L3 label. Repeatable.
    #[arg(short = 'L', long = "fname", value_name = "LABEL")]
    fname: Vec<String>,
}


#[derive(Debug, PartialEq, Eq)]
enum Launch {
    OpenDialog,
    Request(OpenDocument),
    NoDifferences(PathBuf, PathBuf),
}


/// Maps the arguments the way kdiff3 does: three inputs are A B C, two are A B, and `--base` comes first. Two directories without an output compare their differing files in tabs. Paths are cleaned of stray line breaks and quotes; one that is blank after that is dropped.
fn plan_launch(cli: Cli) -> Result<Launch, String> {
    let inputs: Vec<PathBuf> = cli.base.into_iter().chain(cli.files).filter_map(|path| clean_path(&path)).collect();
    let output = cli.output.and_then(|path| clean_path(&path));
    if inputs.len() > 3 {
        return Err(format!("too many input files: {} given, at most 3 allowed", inputs.len()));
    }
    let labels = assign_labels([cli.label_a, cli.label_b, cli.label_c], cli.fname);
    let mut inputs = inputs.into_iter();
    match (inputs.next(), inputs.next(), inputs.next()) {
        (Some(a), Some(b), None) if output.is_none() => match (a.is_dir(), b.is_dir()) {
            (true, true) => {
                let pairs = dir_diff::collect_pairs(&a, &b, &labels)?;
                if pairs.is_empty() {
                    Ok(Launch::NoDifferences(a, b))
                } else {
                    Ok(Launch::Request(OpenDocument::OpenMany(pairs)))
                }
            }
            (true, false) | (false, true) => Err("cannot compare a file with a directory".to_string()),
            (false, false) => Ok(Launch::Request(OpenDocument::Open(OpenFiles { a, b, c: None, output: None, labels, allow_missing: Vec::new() }))),
        },
        (Some(a), Some(b), c) => Ok(Launch::Request(OpenDocument::Open(OpenFiles { a, b, c, output, labels, allow_missing: Vec::new() }))),
        (None, _, _) if output.is_none() && labels == Labels::default() => Ok(Launch::OpenDialog),
        (a, _, _) => {
            let paths = [(Document::A, a), (Document::D, output)]
                .into_iter()
                .filter_map(|(document, path)| path.map(|path| (document, path)))
                .collect();
            Ok(Launch::Request(OpenDocument::Prefill(paths, labels)))
        }
    }
}

/// `--L1`..`--L3` label their document; each `-L` label goes to the next document still without one. Extra `-L` labels are ignored.
fn assign_labels(explicit: [Option<String>; 3], mut next: Vec<String>) -> Labels {
    next.reverse();
    let [a, b, c] = explicit.map(|label| label.or_else(|| next.pop()));
    Labels { a, b, c }
}

fn start_client(ai: &kdiff4_core::AiService) -> std::io::Result<Client> {
    let (client, endpoint) = kdiff4_protocol::in_process();
    kdiff4_core::spawn_host_with_ai(endpoint, kdiff4_core::EngineRegistry::default(), ai.clone())?;
    Ok(client)
}

fn run_gui_session(incoming: mpsc::Receiver<LaunchEvent>, waker: instance::Waker) -> anyhow::Result<Option<RestartRequest>> {
    let ai = kdiff4_core::AiService::new();
    let client = start_client(&ai).context("cannot start the engine host")?;
    let factory_ai = ai.clone();
    let result = kdiff4_gui::run(client, move || start_client(&factory_ai), incoming, move |wake| {
        let _ = waker.set(wake);
    }).context("GUI failed");
    ai.shutdown();
    result
}


fn run_gui(incoming: mpsc::Receiver<LaunchEvent>, waker: instance::Waker) -> anyhow::Result<Option<RestartRequest>> {
    let logger = logging::init();
    let result = run_gui_session(incoming, waker);
    if let Err(error) = &result {
        log::error!("{error:#}");
    }
    log::info!("kdiff4 exits");
    drop(logger);
    result
}


fn run_window(directory: PathBuf) -> anyhow::Result<bool> {
    let logger = logging::init();
    let result = (|| {
        let (server, incoming, waker) = match instance::Server::start(directory).context("cannot receive launch requests")? {
            instance::ServerStart::Started { server, incoming, waker } => (server, incoming, waker),
            instance::ServerStart::AllCanceled => return Ok(true),
        };
        match run_gui_session(incoming, waker) {
            Ok(Some(restart)) => server.hand_off(restart)?,
            Ok(None) => drop(server),
            Err(error) => {
                drop(server);
                return Err(error);
            }
        }
        Ok(true)
    })();
    if let Err(error) = &result {
        log::error!("{error:#}");
    }
    log::info!("kdiff4 exits");
    drop(logger);
    result
}


fn launch_without_files(detach_dispatched: bool) -> anyhow::Result<bool> {
    // Support legacy KDIFF4_RESTORE_TABS=1 restarts when upgrading from v0.25.x, and restore previous tabs when view.restore_tabs is enabled.
    let force_restore = std::env::var_os(instance::RESTORE_TABS_ENV).is_some();
    if !instance::has_window().unwrap_or(false) && kdiff4_gui::has_tabs_to_restore(force_restore) {
        if detach_dispatched {
            if instance::restore_tabs(force_restore).unwrap_or(false) {
                return Ok(true);
            }
        } else {
            let ran_local = Cell::new(false);
            let restored = instance::restore_tabs_with(force_restore, |incoming, waker| {
                ran_local.set(true);
                run_gui(incoming, waker)
            });
            if ran_local.get() {
                return restored.map(|_| true);
            }
            if restored.unwrap_or(false) {
                return Ok(true);
            }
        }
    }
    if detach_dispatched {
        instance::open_dialog()
    } else {
        instance::open_dialog_with(run_gui)
    }
}


fn exit_code(result: anyhow::Result<bool>) -> ExitCode {
    match result {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::FAILURE,
        Err(error) => {
            eprintln!("kdiff4: {error:#}");
            ExitCode::FAILURE
        }
    }
}

/// Usage errors exit with 1, like kdiff3, not clap's 2.
fn main() -> ExitCode {
    if let Some(directory) = std::env::var_os(instance::SERVER_ENV) {
        return exit_code(run_window(PathBuf::from(directory)));
    }
    let has_stdio = console::has_inherited_stdio();
    let has_parent_console = console::attach_to_parent();
    let detach_dispatched = has_parent_console || has_stdio;
    interrupt::install();
    let cli = match Cli::try_parse() {
        Ok(cli) => cli,
        Err(error) => {
            let _ = error.print();
            return if error.use_stderr() { ExitCode::FAILURE } else { ExitCode::SUCCESS };
        }
    };
    let launch = match plan_launch(cli) {
        Ok(launch) => launch,
        Err(message) => {
            eprintln!("kdiff4: {message}");
            return ExitCode::FAILURE;
        }
    };
    match launch {
        Launch::OpenDialog => exit_code(launch_without_files(detach_dispatched)),
        Launch::Request(document) => exit_code(instance::launch_with(document, run_gui)),
        Launch::NoDifferences(left, right) => {
            println!("kdiff4: no differing files in {} and {}", left.display(), right.display());
            ExitCode::SUCCESS
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn launch(args: &[&str]) -> Result<Launch, String> {
        let cli = Cli::try_parse_from(std::iter::once("kdiff4").chain(args.iter().copied())).map_err(|error| error.to_string())?;
        plan_launch(cli)
    }

    fn open(a: &str, b: &str, c: Option<&str>, output: Option<&str>, labels: Labels) -> Launch {
        Launch::Request(OpenDocument::Open(OpenFiles {
            a: PathBuf::from(a),
            b: PathBuf::from(b),
            c: c.map(PathBuf::from),
            output: output.map(PathBuf::from),
            labels,
            allow_missing: Vec::new(),
        }))
    }

    fn label(text: &str) -> Option<String> {
        Some(text.to_string())
    }

    #[test]
    fn two_files_are_a_and_b() {
        assert_eq!(launch(&["a", "b"]), Ok(open("a", "b", None, None, Labels::default())));
    }

    #[test]
    fn stray_line_breaks_and_blank_paths_are_cleaned() {
        assert_eq!(
            launch(&["a\n", " b ", "c\r\n", "-o", "out\n"]),
            Ok(open("a", "b", Some("c"), Some("out"), Labels::default()))
        );
        assert_eq!(launch(&["a", "\n", "b"]), Ok(open("a", "b", None, None, Labels::default())));
    }

    #[test]
    fn three_files_are_a_b_c() {
        assert_eq!(launch(&["a", "b", "c"]), Ok(open("a", "b", Some("c"), None, Labels::default())));
    }

    #[test]
    fn git_mergetool_three_way_call() {
        let args = ["--L1", "Base", "--L2", "Local", "--L3", "Remote", "base", "local", "remote", "-o", "merged"];
        let labels = Labels {
            a: label("Base"),
            b: label("Local"),
            c: label("Remote"),
        };
        assert_eq!(launch(&args), Ok(open("base", "local", Some("remote"), Some("merged"), labels)));
    }

    #[test]
    fn git_mergetool_two_way_call() {
        let args = ["--L1", "Local", "--L2", "Remote", "local", "remote", "-o", "merged"];
        let labels = Labels {
            a: label("Local"),
            b: label("Remote"),
            c: None,
        };
        assert_eq!(launch(&args), Ok(open("local", "remote", None, Some("merged"), labels)));
    }

    #[test]
    fn base_option_makes_positionals_b_and_c() {
        assert_eq!(
            launch(&["--base", "base", "left", "right", "--out", "out"]),
            Ok(open("base", "left", Some("right"), Some("out"), Labels::default()))
        );
        assert_eq!(launch(&["-b", "base", "left"]), Ok(open("base", "left", None, None, Labels::default())));
        assert_eq!(
            launch(&["left", "-b", "base", "right", "--output", "out"]),
            Ok(open("base", "left", Some("right"), Some("out"), Labels::default()))
        );
    }

    #[test]
    fn fname_labels_fill_unlabeled_inputs_in_order() {
        let args = ["--L2", "Two", "-L", "First", "--fname", "Third", "-L", "Extra", "a", "b", "c"];
        let labels = Labels {
            a: label("First"),
            b: label("Two"),
            c: label("Third"),
        };
        assert_eq!(launch(&args), Ok(open("a", "b", Some("c"), None, labels)));
    }

    #[test]
    fn no_arguments_start_the_main_window_with_the_open_dialog() {
        assert_eq!(launch(&[]), Ok(Launch::OpenDialog));
    }

    #[test]
    fn too_few_files_prefill_the_form_in_the_main_window() {
        assert_eq!(
            launch(&["a", "-o", "out"]),
            Ok(Launch::Request(OpenDocument::Prefill(
                vec![(Document::A, PathBuf::from("a")), (Document::D, PathBuf::from("out"))],
                Labels::default()
            )))
        );
        assert_eq!(launch(&["-b", "base"]), Ok(Launch::Request(OpenDocument::Prefill(vec![(Document::A, PathBuf::from("base"))], Labels::default()))));
    }

    #[test]
    fn too_many_files_is_a_usage_error() {
        assert!(launch(&["a", "b", "c", "d"]).unwrap_err().contains("too many input files"));
        assert!(launch(&["-b", "base", "a", "b", "c"]).is_err());
    }

    #[test]
    fn unknown_options_are_rejected() {
        assert!(launch(&["--frobnicate", "a", "b"]).is_err());
    }


    #[test]
    fn two_directories_plan_a_batch_of_differing_file_pairs() {
        let root = std::env::temp_dir().join(format!("kdiff4-cli-dir-diff-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let left = root.join("left");
        let right = root.join("right");
        std::fs::create_dir_all(&left).unwrap();
        std::fs::create_dir_all(&right).unwrap();
        std::fs::write(left.join("same.txt"), "same\n").unwrap();
        std::fs::write(right.join("same.txt"), "same\n").unwrap();

        let left_str = left.to_str().unwrap();
        let right_str = right.to_str().unwrap();
        assert_eq!(launch(&[left_str, right_str]), Ok(Launch::NoDifferences(left.clone(), right.clone())));

        std::fs::write(left.join("first.txt"), "a1\n").unwrap();
        std::fs::write(right.join("first.txt"), "b1\n").unwrap();
        std::fs::write(right.join("second.txt"), "b2\n").unwrap();

        let planned = launch(&[left_str, right_str]).unwrap();
        let Launch::Request(OpenDocument::OpenMany(pairs)) = planned else { panic!("expected batch launch, got {planned:?}") };
        assert_eq!(pairs.len(), 2);
        assert_eq!(pairs[0].a, left.join("first.txt"));
        assert_eq!(pairs[0].b, right.join("first.txt"));
        assert_eq!(pairs[1].a, left.join("second.txt"));
        assert_eq!(pairs[1].b, right.join("second.txt"));
        assert_eq!(pairs[1].allow_missing, [Document::A]);

        let file_str = left.join("first.txt");
        assert!(launch(&[file_str.to_str().unwrap(), right_str]).unwrap_err().contains("file with a directory"));

        // `git difftool -d` with commands like `kdiff4 "$LOCAL" "$REMOTE" "$MERGED"` passes an empty `$MERGED`.
        let planned_with_empty = launch(&[left_str, right_str, ""]).unwrap();
        let Launch::Request(OpenDocument::OpenMany(pairs_with_empty)) = planned_with_empty else {
            panic!("expected batch launch with trailing empty arg, got {planned_with_empty:?}")
        };
        assert_eq!(pairs_with_empty, pairs);

        let _ = std::fs::remove_dir_all(&root);
    }


    #[test]
    fn empty_path_arguments_are_ignored_like_blank_paths() {
        assert_eq!(launch(&["a", "b", ""]), Ok(open("a", "b", None, None, Labels::default())));
        assert_eq!(launch(&["-b", "", "a", "b", "-o", ""]), Ok(open("a", "b", None, None, Labels::default())));
        assert_eq!(launch(&["", "a", "b", "-o", "out"]), Ok(open("a", "b", None, Some("out"), Labels::default())));
        assert_eq!(launch(&[""]), Ok(Launch::OpenDialog));
    }

}
