//! The local AI commands through the protocol, against a mock model server on this computer.

use std::fs;
use std::io::{Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use kdiff4_core::{AiService, EngineRegistry};
use kdiff4_protocol::engine::{MergeStatus, RegionStatus};
use kdiff4_protocol::{
    AiModel, AiState, Change, Choice, Client, Command, Document, ErrorKind, Event, HeuristicOptions, HeuristicProposal, HostMessage, MatchStage, OpenFiles, ProtocolError, RequestId, Snapshot, in_process,
};
use serde_json::json;

const TIMEOUT: Duration = Duration::from_secs(20);
const BASE: &str = "fn main() {\n    testFunc(a);\n    one();\n    two();\n    three();\n    open(x);\n}\n";
const LEFT: &str = "fn main() {\n    testFunc(b);\n    one();\n    two();\n    three();\n    open(y);\n}\n";
const RIGHT: &str = "fn main() {\n    testFuncHandler(a);\n    one();\n    two();\n    three();\n    openFile(x);\n}\n";
const MERGED: &str = "fn main() {\n    testFuncHandler(b);\n    one();\n    two();\n    three();\n    openFile(y);\n}\n";


/// A model server that answers every request with the next of its answers, once the test lets it.
struct MockModel {
    url: String,
    requests: Receiver<String>,
    release: Sender<()>,
}


impl MockModel {
    /// An answer of `None` is an HTTP error.
    fn new(answers: Vec<Option<serde_json::Value>>) -> MockModel {
        let listener = TcpListener::bind("127.0.0.1:0").expect("Test: free port");
        let url = format!("http://{}", listener.local_addr().expect("Test: address"));
        let (request_tx, requests) = mpsc::channel();
        let (release, released) = mpsc::channel();
        thread::spawn(move || {
            for answer in answers {
                let Ok((mut stream, _)) = listener.accept() else { return };
                let _ = request_tx.send(read_request(&mut stream));
                if released.recv().is_err() {
                    return;
                }
                let response = match answer {
                    Some(answer) => format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\ndata: {}\n\ndata: [DONE]\n\n",
                        json!({ "choices": [{ "delta": { "content": answer.to_string() } }] })
                    ),
                    None => "HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string(),
                };
                let _ = stream.write_all(response.as_bytes());
                let _ = stream.shutdown(Shutdown::Write);
                let _ = stream.read_to_end(&mut Vec::new());
            }
        });
        MockModel { url, requests, release }
    }

    fn merging(codes: &[&str]) -> MockModel {
        MockModel::new(codes.iter().map(|code| Some(json!({ "changes_b": "", "changes_c": "", "merged_lines": [code] }))).collect())
    }

    /// Lets the server answer `count` requests, also ones it has not got yet.
    fn answer(&self, count: usize) {
        for _ in 0..count {
            self.release.send(()).expect("Test: the server runs");
        }
    }

    fn next_request(&self) -> String {
        self.requests.recv_timeout(TIMEOUT).expect("Test: the model is asked")
    }
}


fn read_request(stream: &mut TcpStream) -> String {
    let mut header = Vec::new();
    let mut byte = [0u8; 1];
    while !header.ends_with(b"\r\n\r\n") && stream.read(&mut byte).unwrap_or(0) == 1 {
        header.push(byte[0]);
    }
    let header = String::from_utf8_lossy(&header).to_ascii_lowercase();
    let length = header.lines().find_map(|line| line.strip_prefix("content-length:")).and_then(|value| value.trim().parse().ok()).unwrap_or(0);
    let mut body = vec![0u8; length];
    let _ = stream.read_exact(&mut body);
    String::from_utf8_lossy(&body).to_string()
}


struct Tab {
    client: Client,
    host: JoinHandle<()>,
    dir: PathBuf,
}


impl Tab {
    /// Opens `texts` as A, B and C, with D as output when there are three.
    fn open(name: &str, model: &MockModel, texts: &[&str]) -> (Tab, Snapshot) {
        let dir = std::env::temp_dir().join(format!("kdiff4-core-ai-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("Test: directory");
        let paths: Vec<PathBuf> = texts
            .iter()
            .enumerate()
            .map(|(index, text)| {
                let path = dir.join(format!("{index}.rs"));
                fs::write(&path, text).expect("Test: source file");
                path
            })
            .collect();
        let (client, endpoint) = in_process();
        let ai = AiService::with_mock_endpoint(model.url.clone()).expect("Test: loopback mock");
        let host = kdiff4_core::spawn_host_with_ai(endpoint, EngineRegistry::default(), ai).expect("Test: host");
        let mut tab = Tab { client, host, dir };
        let files = OpenFiles { a: paths[0].clone(), b: paths[1].clone(), c: paths.get(2).cloned(), output: paths.get(2).map(|_| tab.dir.join("out.rs")), ..OpenFiles::default() };
        let snapshot = tab.snapshot_of(Command::Open(files));
        (tab, snapshot)
    }

    fn send(&mut self, command: Command) -> RequestId {
        self.client.send(command).expect("Test: the host runs")
    }

    fn next_message(&self) -> HostMessage {
        let deadline = Instant::now() + TIMEOUT;
        loop {
            if let Some(message) = self.client.try_recv().expect("Test: the host runs") {
                return message;
            }
            assert!(Instant::now() < deadline, "no message from the host");
            thread::sleep(Duration::from_millis(1));
        }
    }

    /// Waits for the response to `id`, and gives the events before it. No other response may come first.
    fn finish(&self, id: &RequestId) -> (Vec<Event>, Result<(), ProtocolError>) {
        let mut events = Vec::new();
        loop {
            match self.next_message() {
                HostMessage::Event(event) => events.push(event),
                HostMessage::Response(response) => {
                    assert_eq!(response.id, *id, "another request was answered first: {:?}", response.result);
                    return (events, response.result);
                }
            }
        }
    }

    fn run(&mut self, command: Command) -> (Vec<Event>, Result<(), ProtocolError>) {
        let id = self.send(command);
        self.finish(&id)
    }

    fn snapshot_of(&mut self, command: Command) -> Snapshot {
        let (events, result) = self.run(command);
        assert_eq!(result, Ok(()));
        events.into_iter().find_map(|event| if let Event::Snapshot(snapshot) = event { Some(snapshot) } else { None }).expect("Test: a snapshot")
    }

    fn snapshot(&mut self) -> Snapshot {
        self.snapshot_of(Command::Resync)
    }

    fn close(self) {
        drop(self.client);
        self.host.join().expect("Test: the host ends");
        let _ = fs::remove_dir_all(&self.dir);
    }
}


fn conflicts(snapshot: &Snapshot) -> Vec<usize> {
    snapshot.merge.iter().enumerate().filter(|(_, state)| state.is_unresolved()).map(|(region, _)| region).collect()
}


fn output(snapshot: &Snapshot) -> &str {
    &snapshot.output.as_ref().expect("Test: a merge").text
}


fn output_edits(events: &[Event]) -> usize {
    events.iter().filter(|event| matches!(event, Event::Delta(delta) if matches!(delta.change, Change::OutputEdited { .. }))).count()
}


fn resolve_all(snapshot: &Snapshot) -> Command {
    Command::ResolveAllConflictsWithAi { base: snapshot.revision.clone(), language: "Rust".to_string(), model: AiModel::default() }
}


fn find_with_ai() -> Command {
    let options = HeuristicOptions { use_ai: true, ..HeuristicOptions::default() };
    Command::ProposeHeuristicAlignments { language: "Rust".to_string(), options, within: None, model: AiModel::default() }
}


fn proposal(events: Vec<Event>) -> HeuristicProposal {
    events.into_iter().find_map(|event| if let Event::HeuristicProposal(proposal) = event { Some(proposal) } else { None }).expect("Test: a proposal")
}


/// `same` is found without AI; the other functions share nothing but their purpose.
const RENAMED: [&str; 2] = [
    "fn same() {\n    a();\n    b();\n}\n\nfn load_config(path: &Path) -> Config {\n    let text = read(path);\n    toml::parse(text)\n}\n",
    "fn same() {\n    a();\n    b();\n}\n\nfn settings_from_disk() -> Settings {\n    Settings { size: 1 }\n}\n",
];


#[test]
fn one_conflict_is_resolved_and_can_be_undone_and_redone() {
    let model = MockModel::merging(&["    testFuncHandler(b);\n"]);
    let (mut tab, opened) = Tab::open("one", &model, &[BASE, LEFT, RIGHT]);
    let found = conflicts(&opened);
    assert_eq!(found.len(), 2);
    model.answer(1);
    let command = Command::ResolveConflictWithAi { base: opened.revision.clone(), region: found[0], language: "Rust".to_string(), model: AiModel::default() };
    let (events, result) = tab.run(command);
    assert_eq!((output_edits(&events), result), (1, Ok(())));
    let prompt = model.next_request();
    assert!(["testFunc(a)", "testFunc(b)", "testFuncHandler(a)"].iter().all(|hunk| prompt.contains(hunk)));
    let resolved = tab.snapshot();
    assert_eq!(conflicts(&resolved), found[1..]);
    assert!(resolved.merge[found[0]].ai_resolved);
    assert!(output(&resolved).contains("    testFuncHandler(b);\n"));
    assert_eq!(tab.run(Command::Undo).1, Ok(()));
    let undone = tab.snapshot();
    assert_eq!((conflicts(&undone), output(&undone)), (found, output(&opened)));
    assert!(!undone.merge.iter().any(|state| state.ai_resolved));
    assert_eq!(tab.run(Command::Redo).1, Ok(()));
    let redone = tab.snapshot();
    assert_eq!((redone.merge.clone(), output(&redone)), (resolved.merge.clone(), output(&resolved)));
    tab.close();
}

#[test]
fn all_conflicts_are_resolved_as_one_undo_step() {
    let model = MockModel::merging(&["    testFuncHandler(b);\n", "    openFile(y);\n"]);
    let (mut tab, opened) = Tab::open("all", &model, &[BASE, LEFT, RIGHT]);
    model.answer(2);
    let (events, result) = tab.run(resolve_all(&opened));
    assert_eq!((output_edits(&events), result), (1, Ok(())));
    assert_eq!(output(&tab.snapshot()), MERGED);
    assert_eq!(tab.run(Command::Undo).1, Ok(()));
    let undone = tab.snapshot();
    assert_eq!((conflicts(&undone), output(&undone)), (conflicts(&opened), output(&opened)));
    tab.close();
}

/// B removes the scope and C changes what is in it. The line-based merge settles a part of the block next to the conflict.
const OFFSET_BLOCK: [&str; 3] = [
    "fn update(dt: f32) {\n    if is_alive() {\n        step(dt);\n        animate(dt);\n    }\n}\n",
    "fn update(dt: f32) {\n    if !is_alive() {\n        return;\n    }\n    step(dt);\n    animate(dt);\n}\n",
    "fn update(dt: f32) {\n    if is_alive() {\n        step(dt * speed);\n        animate(dt);\n        regenerate(dt);\n    }\n}\n",
];


#[test]
fn a_moved_block_is_merged_together_with_the_part_that_was_settled_automatically() {
    let model = MockModel::merging(&["    if !is_alive() {\n        return;\n    }\n    step(dt * speed);\n    animate(dt);\n    regenerate(dt);\n"]);
    let (mut tab, opened) = Tab::open("offset", &model, &OFFSET_BLOCK);
    let found = conflicts(&opened);
    assert_eq!(found.len(), 1);
    model.answer(1);
    let (events, result) = tab.run(resolve_all(&opened));
    assert_eq!((output_edits(&events), result), (1, Ok(())));
    let resolved = tab.snapshot();
    assert_eq!(output(&resolved), "fn update(dt: f32) {\n    if !is_alive() {\n        return;\n    }\n    step(dt * speed);\n    animate(dt);\n    regenerate(dt);\n}\n");
    assert!(resolved.merge.len() < opened.merge.len(), "the regions of the block are joined");
    assert_eq!(resolved.merge.iter().filter(|state| state.ai_resolved).count(), 1);
    assert_eq!(tab.run(Command::Undo).1, Ok(()));
    let undone = tab.snapshot();
    assert_eq!((undone.merge.clone(), output(&undone)), (opened.merge.clone(), output(&opened)));
    assert_eq!(tab.run(Command::Redo).1, Ok(()));
    let redone = tab.snapshot();
    assert_eq!((redone.merge.clone(), output(&redone)), (resolved.merge.clone(), output(&resolved)));
    tab.close();
}

#[test]
fn a_neighbor_the_user_chose_is_not_merged_anew() {
    let model = MockModel::merging(&["    if !is_alive() {\n        return;\n    }\n    {\n        step(dt * speed);\n        animate(dt);\n        regenerate(dt);\n"]);
    let (mut tab, opened) = Tab::open("offset-chosen", &model, &OFFSET_BLOCK);
    let conflict = conflicts(&opened)[0];
    let settled = opened.comparison.regions.iter().position(|region| region.status == RegionStatus::Merge(MergeStatus::ChangedInB)).unwrap();
    assert_eq!(tab.run(Command::SetChoice { base: opened.revision.clone(), region: settled, choice: Choice::Hunks(vec![Document::C]) }).1, Ok(()));
    let chosen = tab.snapshot();
    model.answer(1);
    assert_eq!(tab.run(Command::ResolveConflictWithAi { base: chosen.revision.clone(), region: conflict, language: "Rust".to_string(), model: AiModel::default() }).1, Ok(()));
    let after = tab.snapshot();
    assert!(after.merge[conflict].ai_resolved);
    assert_eq!(after.merge.len(), chosen.merge.len());
    assert_eq!(after.merge[settled], chosen.merge[settled]);
    tab.close();
}

#[test]
fn canceling_ai_changes_nothing_and_the_tab_answers_meanwhile() {
    let model = MockModel::merging(&["    testFuncHandler(b);\n"]);
    let (mut tab, opened) = Tab::open("cancel", &model, &[BASE, LEFT, RIGHT]);
    let resolving = tab.send(resolve_all(&opened));
    model.next_request();
    assert_eq!(output(&tab.snapshot()), output(&opened));
    let (_, busy) = tab.run(find_with_ai());
    assert_eq!(busy.map_err(|error| (error.kind, error.message)), Err((ErrorKind::InvalidRequest, "AI is already working in this tab".to_string())));
    let canceling = tab.send(Command::Cancel);
    let (events, result) = tab.finish(&resolving);
    assert_eq!((output_edits(&events), result.map_err(|error| error.kind)), (0, Err(ErrorKind::Canceled)));
    assert_eq!(tab.finish(&canceling).1, Ok(()));
    let after = tab.snapshot();
    assert_eq!((conflicts(&after), output(&after)), (conflicts(&opened), output(&opened)));
    tab.close();
}

#[test]
fn a_choice_made_while_ai_works_is_kept() {
    let model = MockModel::merging(&["    testFuncHandler(b);\n", "    openFile(y);\n"]);
    let (mut tab, opened) = Tab::open("choice", &model, &[BASE, LEFT, RIGHT]);
    let first = conflicts(&opened)[0];
    let resolving = tab.send(resolve_all(&opened));
    model.next_request();
    assert_eq!(tab.run(Command::SetChoice { base: opened.revision.clone(), region: first, choice: Choice::Hunks(vec![Document::B]) }).1, Ok(()));
    model.answer(2);
    let (events, result) = tab.finish(&resolving);
    assert_eq!(output_edits(&events), 1);
    assert!(result.is_err(), "one conflict was not resolved by AI");
    let after = tab.snapshot();
    assert_eq!(after.merge[first].choice, Choice::Hunks(vec![Document::B]));
    assert_eq!(output(&after), MERGED.replace("testFuncHandler(b)", "testFunc(b)"));
    tab.close();
}

#[test]
fn a_reload_cancels_ai() {
    let model = MockModel::merging(&["    testFuncHandler(b);\n"]);
    let (mut tab, opened) = Tab::open("reload", &model, &[BASE, LEFT, RIGHT]);
    let resolving = tab.send(resolve_all(&opened));
    model.next_request();
    let reloading = tab.send(Command::Reload { confirmed: true });
    assert_eq!(tab.finish(&resolving).1.map_err(|error| error.kind), Err(ErrorKind::Canceled));
    assert_eq!(tab.finish(&reloading).1, Ok(()));
    assert_eq!(conflicts(&tab.snapshot()), conflicts(&opened));
    tab.close();
}

#[test]
fn heuristics_with_ai_leave_the_tab_usable_and_add_the_pairs_of_the_model() {
    let model = MockModel::new(vec![Some(json!({ "pairs": [{ "left": 1, "right": 1 }] }))]);
    let (mut tab, _) = Tab::open("heuristics", &model, &RENAMED);
    let finding = tab.send(find_with_ai());
    let prompt = model.next_request();
    assert!(prompt.contains("load_config") && prompt.contains("settings_from_disk") && !prompt.contains("same()"));
    tab.snapshot();
    model.answer(1);
    let (events, result) = tab.finish(&finding);
    assert_eq!(result, Ok(()));
    let proposal = proposal(events);
    assert_eq!((proposal.cause, proposal.ai_notice), (Some(finding), None));
    let by_ai: Vec<bool> = proposal.matches.iter().map(|found| found.stage == MatchStage::Ai).collect();
    assert_eq!(by_ai, [false, true]);
    tab.close();
}

#[test]
fn canceled_heuristics_with_ai_propose_nothing() {
    let model = MockModel::new(vec![Some(json!({ "pairs": [] }))]);
    let (mut tab, _) = Tab::open("heuristics-cancel", &model, &RENAMED);
    let finding = tab.send(find_with_ai());
    model.next_request();
    let canceling = tab.send(Command::Cancel);
    let (events, result) = tab.finish(&finding);
    assert_eq!(result.map_err(|error| error.kind), Err(ErrorKind::Canceled));
    assert!(!events.iter().any(|event| matches!(event, Event::HeuristicProposal(_))));
    assert_eq!(tab.finish(&canceling).1, Ok(()));
    tab.close();
}

#[test]
fn heuristics_keep_the_other_matches_when_ai_fails_and_say_so() {
    let model = MockModel::new(vec![None]);
    let (mut tab, _) = Tab::open("heuristics-failure", &model, &RENAMED);
    model.answer(1);
    let (events, result) = tab.run(find_with_ai());
    assert_eq!(result, Ok(()));
    let proposal = proposal(events);
    assert_eq!(proposal.matches.len(), 1);
    assert!(proposal.ai_notice.is_some_and(|notice| notice.starts_with("AI did not check every entity: ")));
    tab.close();
}

#[test]
fn the_model_is_turned_on_and_off_through_the_protocol() {
    let model = MockModel::new(Vec::new());
    let (mut tab, _) = Tab::open("toggle", &model, &[BASE, LEFT]);
    let load = |model| Command::LoadAi { model, download: false };
    let mut state_after = |command| {
        assert_eq!(tab.run(command).1, Ok(()));
        let (events, result) = tab.run(Command::QueryAiStatus);
        assert_eq!(result, Ok(()));
        events.into_iter().rev().find_map(|event| if let Event::AiStatus(status) = event { Some(status.state) } else { None })
    };
    assert!(matches!(state_after(load(AiModel::Qwen7B)), Some(AiState::Loaded { model: AiModel::Qwen7B, .. })));
    assert!(matches!(state_after(load(AiModel::Qwen14B)), Some(AiState::Loaded { model: AiModel::Qwen14B, .. })));
    assert_eq!(state_after(Command::UnloadAi), Some(AiState::Unloaded));
    tab.close();
}

#[test]
fn a_superset_conflict_resolves_without_duplicating_the_shared_line() {
    let a = "void run() {\n    sceneResPath = levelPrefabInfo.tag.GetURISubpath();\n}\n";
    let b = "void run() {\n    sceneResPath = resTAG::GetURISubpath(levelPrefabInfo.tag.Value());\n    memFs->EraseFile(sceneResPath);\n}\n";
    let c = "void run() {\n    sceneResPath = levelPrefabInfo.tag.GetURISubpath();\n    memFs->EraseFile(sceneResPath);\n}\n";
    let merged = "    sceneResPath = resTAG::GetURISubpath(levelPrefabInfo.tag.Value());\n    memFs->EraseFile(sceneResPath);\n";
    let model = MockModel::merging(&[merged]);
    let (mut tab, opened) = Tab::open("superset", &model, &[a, b, c]);
    let found = conflicts(&opened);
    assert_eq!(found.len(), 1);
    model.answer(1);
    let command = Command::ResolveConflictWithAi { base: opened.revision.clone(), region: found[0], language: "C++".to_string(), model: AiModel::default() };
    let (events, result) = tab.run(command);
    assert_eq!((output_edits(&events), result), (1, Ok(())));
    let resolved = tab.snapshot();
    assert_eq!(output(&resolved), b);
    assert!(resolved.merge[found[0]].ai_resolved);
    tab.close();
}
