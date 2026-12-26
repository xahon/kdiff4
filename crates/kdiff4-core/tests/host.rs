use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use kdiff4_protocol::engine::{CharDiff, CompareInput, Comparison, ComparisonEngine, ComparisonOptions, EngineCapabilities, EngineError, Job, MergeStatus, RegionStatus, SourceLines};
use kdiff4_protocol::{
    Alignments, Change, Choice, Client, Command, CurrentRegion, Delta, Document, EolChoice, EolStyle, ErrorKind, Event, HostMessage, JobKind, Labels, MarkStatus, Navigation, OpenFiles, OutputEdit,
    OutputReplacement, Response, Revision, Snapshot, in_process,
};

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("kdiff4-core-host-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn write(dir: &Path, name: &str, text: &str) -> PathBuf {
    let path = dir.join(name);
    fs::write(&path, text).unwrap();
    path
}

fn start() -> (Client, JoinHandle<()>) {
    let (client, endpoint) = in_process();
    let host = kdiff4_core::spawn_host(endpoint).unwrap();
    (client, host)
}

fn next_raw_message(client: &Client) -> HostMessage {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(message) = client.try_recv().unwrap() {
            return message;
        }
        assert!(Instant::now() < deadline, "no message from the host");
        std::thread::sleep(Duration::from_millis(1));
    }
}


fn next_message(client: &Client) -> HostMessage {
    loop {
        match next_raw_message(client) {
            HostMessage::Event(Event::Progress(_)) => continue,
            other => return other,
        }
    }
}

fn expect_snapshot(client: &Client) -> Snapshot {
    match next_message(client) {
        HostMessage::Event(Event::Snapshot(snapshot)) => snapshot,
        other => panic!("expected a snapshot, got {other:?}"),
    }
}

fn expect_delta(client: &Client) -> Delta {
    match next_message(client) {
        HostMessage::Event(Event::Delta(delta)) => delta,
        other => panic!("expected a delta, got {other:?}"),
    }
}

fn expect_ok(client: &Client, id: kdiff4_protocol::RequestId) {
    assert_eq!(next_message(client), HostMessage::Response(Response { id, result: Ok(()) }));
}

#[test]
fn choose_everywhere_warns_then_saves_the_sources_final_line_break() {
    let dir = temp_dir("choose-everywhere");
    let a = write(&dir, "a.txt", "base");
    let b = write(&dir, "b.txt", "left\n");
    let c = write(&dir, "c.txt", "right\n");
    let output = dir.join("out.txt");
    let (mut client, host) = start();
    let id = client.send(Command::Open(OpenFiles { a, b, c: Some(c), output: Some(output.clone()), ..OpenFiles::default() })).unwrap();
    let base = expect_snapshot(&client).revision;
    expect_ok(&client, id);

    let id = client.send(Command::EditOutput(OutputEdit { base, range: 0..0, text: "manual\n".to_string(), region: None })).unwrap();
    let base = expect_delta(&client).revision;
    expect_ok(&client, id);

    let id = client.send(Command::ChooseEverywhere { base, document: Document::C, confirmed: false }).unwrap();
    let HostMessage::Response(Response { id: response_id, result: Err(error) }) = next_message(&client) else {
        panic!("expected a confirmation request");
    };
    assert_eq!(response_id, id);
    assert_eq!(error.kind, ErrorKind::NeedsConfirmation);

    let id = client.send(Command::ChooseEverywhere { base, document: Document::C, confirmed: true }).unwrap();
    assert!(matches!(expect_delta(&client).change, Change::OutputEdited { text, .. } if text == "right\n"));
    expect_ok(&client, id);
    let id = client.send(Command::Save).unwrap();
    assert_eq!(expect_delta(&client).change, Change::OutputSaved(output.clone()));
    expect_ok(&client, id);
    assert_eq!(fs::read(&output).unwrap(), b"right\n");

    let id = client.send(Command::Undo).unwrap();
    assert!(matches!(expect_delta(&client).change, Change::OutputEdited { text, .. } if text == "manual\n"));
    expect_ok(&client, id);
    let id = client.send(Command::Save).unwrap();
    assert_eq!(expect_delta(&client).change, Change::OutputSaved(output.clone()));
    expect_ok(&client, id);
    assert_eq!(fs::read(&output).unwrap(), b"manual");

    drop(client);
    host.join().unwrap();
}

#[test]
fn open_sends_snapshot_then_ok_response() {
    let dir = temp_dir("open");
    let a = write(&dir, "a.txt", "base\n");
    let b = write(&dir, "b.txt", "left\n");
    let c = write(&dir, "c.txt", "right\n");
    let output = write(&dir, "out.txt", "merged\n");
    let (mut client, host) = start();

    let labels = Labels {
        a: Some("Base".to_string()),
        b: None,
        c: None,
    };
    let id = client
        .send(Command::Open(OpenFiles {
            a,
            b,
            c: Some(c),
            output: Some(output.clone()),
            labels,
            ..OpenFiles::default()
        }))
        .unwrap();
    let snapshot = expect_snapshot(&client);
    let lines: Vec<(Document, &str)> = snapshot.documents.iter().map(|text| (text.document.clone(), text.line(0))).collect();
    assert_eq!(lines, [(Document::A, "base"), (Document::B, "left"), (Document::C, "right")]);
    assert_eq!(snapshot.documents[0].label.as_deref(), Some("Base"));
    let d = snapshot.output.unwrap();
    assert_eq!(d.path, Some(output));
    assert_eq!(d.text, "", "an existing output file is not loaded; D is the merge, here one unresolved conflict");
    assert!(snapshot.merge[0].is_unresolved());
    assert_eq!(snapshot.engine.id, kdiff4_core::BUILTIN_ENGINE_ID);
    let statuses: Vec<RegionStatus> = snapshot.comparison.regions.iter().map(|region| region.status.clone()).collect();
    assert_eq!(statuses, [RegionStatus::Merge(MergeStatus::Conflict)]);
    assert_eq!(snapshot.current_region, Some(0));
    expect_ok(&client, id);

    drop(client);
    host.join().unwrap();
}


#[test]
fn open_selects_the_first_conflict_or_difference_directly_and_through_the_protocol() {
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../test_data/navigation");
    let cases = [
        ("conflicts", "base.txt", "left.txt", Some("right.txt"), Some(3)),
        ("automatic", "base.txt", "left.txt", Some("base.txt"), Some(1)),
        ("two-way", "base.txt", "left.txt", None, Some(1)),
        ("identical", "base.txt", "base.txt", Some("base.txt"), None),
        ("identical-two-way", "base.txt", "base.txt", None, None),
        ("empty", "empty.txt", "empty.txt", Some("empty.txt"), None),
        ("empty-two-way", "empty.txt", "empty.txt", None, None),
    ];
    let (mut client, host) = start();
    for (name, a, b, c, expected) in cases {
        let files = OpenFiles {
            a: fixtures.join(a),
            b: fixtures.join(b),
            c: c.map(|path| fixtures.join(path)),
            ..OpenFiles::default()
        };
        let session = kdiff4_core::Session::open(&files, &kdiff4_core::BuiltinEngine).unwrap();
        assert_eq!(session.current_region(), expected, "{name}: direct session");
        let id = client.send(Command::Open(files)).unwrap();
        let snapshot = expect_snapshot(&client);
        assert_eq!(snapshot.current_region, expected, "{name}: protocol snapshot");
        assert_eq!(snapshot.revision, Revision(1), "{name}: opening does not advance the revision");
        assert!(!snapshot.output.as_ref().is_some_and(|output| output.modified), "{name}: opening does not modify D");
        expect_ok(&client, id);
    }
    drop(client);
    host.join().unwrap();
}


#[test]
fn open_missing_file_sends_error_response_only() {
    let dir = temp_dir("missing");
    let a = write(&dir, "a.txt", "a");
    let (mut client, host) = start();

    let id = client
        .send(Command::Open(OpenFiles {
            a,
            b: dir.join("missing.txt"),
            ..OpenFiles::default()
        }))
        .unwrap();
    let HostMessage::Response(response) = next_message(&client) else {
        panic!("expected a response");
    };
    assert_eq!(response.id, id);
    let error = response.result.unwrap_err();
    assert_eq!(error.kind, ErrorKind::Io);
    assert!(error.message.contains("missing.txt"), "{}", error.message);
    assert_eq!(client.try_recv(), Ok(None));

    drop(client);
    host.join().unwrap();
}

#[test]
fn commands_before_open_are_rejected() {
    let (mut client, host) = start();
    let id = client.send(Command::Save).unwrap();
    let HostMessage::Response(response) = next_message(&client) else {
        panic!("expected a response");
    };
    assert_eq!(response.id, id);
    assert_eq!(response.result.unwrap_err().kind, ErrorKind::InvalidRequest);
    drop(client);
    host.join().unwrap();
}

#[test]
fn reload_asks_before_dropping_work_then_sends_a_snapshot() {
    let dir = temp_dir("reload-all");
    let a = write(&dir, "a.txt", "a\n");
    let b = write(&dir, "b.txt", "b\n");
    let c = write(&dir, "c.txt", "c\n");
    let (mut client, host) = start();

    let id = client
        .send(Command::Open(OpenFiles {
            a,
            b,
            c: Some(c),
            ..OpenFiles::default()
        }))
        .unwrap();
    let snapshot = expect_snapshot(&client);
    expect_ok(&client, id);
    let id = client
        .send(Command::SetChoice {
            base: snapshot.revision.clone(),
            region: 0,
            choice: Choice::Hunks(vec![Document::B]),
        })
        .unwrap();
    expect_delta(&client);
    expect_ok(&client, id);

    write(&dir, "c.txt", "a\n");
    let id = client.send(Command::Reload { confirmed: false }).unwrap();
    let HostMessage::Response(response) = next_message(&client) else {
        panic!("expected a response");
    };
    assert_eq!(response.id, id);
    assert_eq!(response.result.unwrap_err().kind, ErrorKind::NeedsConfirmation);

    let id = client.send(Command::Reload { confirmed: true }).unwrap();
    let snapshot = expect_snapshot(&client);
    expect_ok(&client, id);
    assert_eq!(snapshot.documents[2].line(0), "a");
    assert_eq!(snapshot.output.unwrap().text, "b\n", "C now equals A, so B is taken without a choice");

    drop(client);
    host.join().unwrap();
}

#[test]
fn edit_save_and_reload_go_through_deltas() {
    let dir = temp_dir("round-trip");
    let a = write(&dir, "a.txt", "a\r\n");
    let b = write(&dir, "b.txt", "b\r\n");
    let c = write(&dir, "c.txt", "c\r\n");
    let (mut client, host) = start();

    let id = client
        .send(Command::Open(OpenFiles {
            a,
            b,
            c: Some(c),
            ..OpenFiles::default()
        }))
        .unwrap();
    let snapshot = expect_snapshot(&client);
    expect_ok(&client, id);
    assert_eq!(snapshot.output.as_ref().unwrap().path, None);
    assert!(snapshot.merge[0].is_unresolved());

    let target = dir.join("saved.txt");
    let id = client.send(Command::SaveAs(target.clone())).unwrap();
    let HostMessage::Response(response) = next_message(&client) else {
        panic!("expected a response");
    };
    assert_eq!(response.id, id);
    assert!(response.result.unwrap_err().message.contains("unresolved"));

    let id = client
        .send(Command::EditOutput(OutputEdit {
            base: snapshot.revision.clone(),
            range: 0..0,
            text: "x\n".to_string(),
            region: None,
        }))
        .unwrap();
    let delta = expect_delta(&client);
    assert_eq!((delta.revision.clone(), delta.cause.clone()), (Revision(2), Some(id.clone())));
    let Change::OutputEdited { range, text, modified, merge } = delta.change else {
        panic!("expected an output change");
    };
    assert_eq!((range, text.as_str(), modified), (0..0, "x\n", true));
    assert!(merge.merge[0].edited);
    expect_ok(&client, id);

    let stale = client
        .send(Command::EditOutput(OutputEdit {
            base: Revision(1),
            range: 0..0,
            text: "y".to_string(),
            region: None,
        }))
        .unwrap();
    let HostMessage::Response(response) = next_message(&client) else {
        panic!("expected a response");
    };
    assert_eq!(response.id, stale);
    assert!(response.result.is_err());

    let id = client.send(Command::SaveAs(target.clone())).unwrap();
    assert_eq!(expect_delta(&client).change, Change::OutputSaved(target.clone()));
    expect_ok(&client, id);
    assert_eq!(fs::read(&target).unwrap(), b"x\r\n");

    let id = client.send(Command::Undo).unwrap();
    let Change::OutputEdited { range, text, modified, .. } = expect_delta(&client).change else {
        panic!("expected an output change");
    };
    assert_eq!((range, text.as_str(), modified), (0..2, "", true));
    expect_ok(&client, id);
    let id = client.send(Command::Redo).unwrap();
    let Change::OutputEdited { modified, .. } = expect_delta(&client).change else {
        panic!("expected an output change");
    };
    assert!(!modified);
    expect_ok(&client, id);

    let id = client
        .send(Command::SetChoice {
            base: Revision(5),
            region: 0,
            choice: Choice::Hunks(vec![Document::C]),
        })
        .unwrap();
    let delta = expect_delta(&client);
    assert!(matches!(delta.change, Change::OutputEdited { ref text, .. } if text == "c\n"));
    expect_ok(&client, id);
    let id = client
        .send(Command::ChooseForUnresolved {
            base: Revision(6),
            document: Document::B,
        })
        .unwrap();
    expect_ok(&client, id);

    let new_b = write(&dir, "b2.txt", "b2\n");
    let id = client
        .send(Command::LoadSource {
            document: Document::B,
            path: new_b,
        })
        .unwrap();
    let snapshot = expect_snapshot(&client);
    assert_eq!(snapshot.revision, Revision(7));
    assert_eq!(snapshot.documents[1].line(0), "b2");
    assert_eq!(snapshot.comparison.regions.len(), 1);
    assert_eq!(snapshot.comparison.regions[0].status, RegionStatus::Merge(MergeStatus::Conflict));
    assert_eq!(snapshot.output.as_ref().unwrap().text, "");
    expect_ok(&client, id);

    let id = client.send(Command::Undo).unwrap();
    expect_ok(&client, id);

    let id = client.send(Command::Resync).unwrap();
    let snapshot = expect_snapshot(&client);
    assert_eq!(snapshot.revision, Revision(7));
    expect_ok(&client, id);

    drop(client);
    host.join().unwrap();
}

#[test]
fn replacements_arrive_as_one_delta_that_one_undo_takes_back() {
    let dir = temp_dir("replace");
    let text = "one foo\ntwo\nfoo three\n";
    let files = OpenFiles {
        a: write(&dir, "a.txt", text),
        b: write(&dir, "b.txt", text),
        c: None,
        output: Some(dir.join("out.txt")),
        ..OpenFiles::default()
    };
    let (mut client, host) = start();
    let id = client.send(Command::Open(files)).unwrap();
    let snapshot = expect_snapshot(&client);
    expect_ok(&client, id);

    let replacements = vec![OutputReplacement { range: 4..7, text: "x".to_string() }, OutputReplacement { range: 12..15, text: "x".to_string() }];
    let id = client.send(Command::ReplaceInOutput { base: snapshot.revision.clone(), replacements }).unwrap();
    let delta = expect_delta(&client);
    assert_eq!((delta.revision.clone(), delta.cause.clone()), (Revision(snapshot.revision.0 + 1), Some(id.clone())));
    let Change::OutputEdited { range, text: inserted, modified, .. } = delta.change else {
        panic!("expected an output change");
    };
    assert_eq!((range, inserted.as_str(), modified), (4..15, "x\ntwo\nx", true));
    expect_ok(&client, id);

    let id = client.send(Command::ReplaceInOutput { base: delta.revision.clone(), replacements: Vec::new() }).unwrap();
    expect_ok(&client, id);

    let id = client.send(Command::Undo).unwrap();
    let Change::OutputEdited { range, text: restored, modified, .. } = expect_delta(&client).change else {
        panic!("expected an output change");
    };
    assert_eq!((range, restored.as_str(), modified), (4..11, "foo\ntwo\nfoo", false));
    expect_ok(&client, id);

    drop(client);
    host.join().unwrap();
}

#[test]
fn a_line_ending_conflict_is_settled_by_choosing_a_style_before_saving() {
    let dir = temp_dir("eol-conflict");
    let a = write(&dir, "a.txt", "a\r\n");
    let b = write(&dir, "b.txt", "a\n");
    let c = write(&dir, "c.txt", "a\n");
    let target = dir.join("out.txt");
    let (mut client, host) = start();

    let id = client
        .send(Command::Open(OpenFiles {
            a,
            b,
            c: Some(c),
            output: Some(target.clone()),
            ..OpenFiles::default()
        }))
        .unwrap();
    let snapshot = expect_snapshot(&client);
    expect_ok(&client, id);
    assert_eq!(snapshot.documents.iter().map(|document| document.eol).collect::<Vec<_>>(), [Some(EolStyle::CrLf), Some(EolStyle::Lf), Some(EolStyle::Lf)]);
    assert_eq!(snapshot.output.as_ref().unwrap().eol, EolChoice::Conflict);

    let id = client.send(Command::Save).unwrap();
    let HostMessage::Response(response) = next_message(&client) else {
        panic!("expected a response");
    };
    assert_eq!(response.id, id);
    assert_eq!(response.result.unwrap_err().kind, ErrorKind::EolConflict);
    assert!(!target.exists());

    let id = client.send(Command::SetOutputEol(EolStyle::CrLf)).unwrap();
    let delta = expect_delta(&client);
    assert_eq!((delta.revision.clone(), delta.cause.clone(), delta.change), (Revision(2), Some(id.clone()), Change::OutputEolChanged(EolChoice::Style(EolStyle::CrLf))));
    expect_ok(&client, id);

    let id = client.send(Command::Save).unwrap();
    assert_eq!(expect_delta(&client).change, Change::OutputSaved(target.clone()));
    expect_ok(&client, id);
    assert_eq!(fs::read(&target).unwrap(), b"a\r\n");

    drop(client);
    host.join().unwrap();
}

#[test]
fn navigation_broadcasts_the_current_region_without_a_new_revision() {
    let dir = temp_dir("navigate");
    let a = write(&dir, "a.txt", "s\na\n");
    let b = write(&dir, "b.txt", "s\nb\n");
    let c = write(&dir, "c.txt", "s\nc\n");
    let (mut client, host) = start();
    let id = client
        .send(Command::Open(OpenFiles {
            a,
            b,
            c: Some(c),
            ..OpenFiles::default()
        }))
        .unwrap();
    let snapshot = expect_snapshot(&client);
    assert_eq!(snapshot.current_region, Some(1));
    expect_ok(&client, id);

    let id = client
        .send(Command::Navigate {
            base: snapshot.revision.clone(),
            from: Some(0),
            to: Navigation::NextConflict,
            include_alignments: false,
        })
        .unwrap();
    assert_eq!(
        next_message(&client),
        HostMessage::Event(Event::CurrentRegion(CurrentRegion {
            revision: snapshot.revision.clone(),
            region: Some(1),
            cause: Some(id.clone())
        }))
    );
    expect_ok(&client, id);

    let id = client
        .send(Command::Navigate {
            base: snapshot.revision.clone(),
            from: None,
            to: Navigation::NextConflict,
            include_alignments: false,
        })
        .unwrap();
    expect_ok(&client, id);

    let options = ComparisonOptions {
        try_hard: true,
        ..ComparisonOptions::default()
    };
    let id = client.send(Command::SetComparisonOptions(options.clone())).unwrap();
    let snapshot = expect_snapshot(&client);
    assert_eq!(snapshot.options, options);
    assert_eq!(snapshot.current_region, None);
    expect_ok(&client, id);

    let options = ComparisonOptions {
        ignore_whitespace: true,
        ..options
    };
    let id = client.send(Command::SetComparisonOptions(options.clone())).unwrap();
    let reflowed = expect_snapshot(&client);
    assert_eq!(reflowed.options, options);
    assert_eq!(reflowed.comparison, snapshot.comparison);
    assert_eq!(reflowed.output, snapshot.output);
    assert_eq!(reflowed.merge, snapshot.merge);
    expect_ok(&client, id);

    drop(client);
    host.join().unwrap();
}

#[test]
fn a_mark_can_be_stretched_through_the_protocol() {
    let dir = temp_dir("stretch");
    let a = write(&dir, "a.txt", "1
2
3
4
");
    let b = write(&dir, "b.txt", "1
2
3
4
");
    let (mut client, host) = start();
    let id = client.send(Command::Open(OpenFiles { a, b, ..OpenFiles::default() })).unwrap();
    expect_snapshot(&client);
    expect_ok(&client, id);
    let id = client.send(Command::MarkAlignment { document: Document::A, lines: 1..2 }).unwrap();
    expect_delta(&client);
    expect_ok(&client, id);

    let id = client.send(Command::SetAlignmentMarkLines { document: Document::A, number: 1, lines: 1..4 }).unwrap();
    let delta = expect_delta(&client);
    let Change::AlignmentsChanged(alignments) = delta.change else {
        panic!("expected the marks")
    };
    assert_eq!(alignments.marks.iter().map(|mark| mark.lines.clone()).collect::<Vec<_>>(), [1..4]);
    expect_ok(&client, id);

    let id = client.send(Command::SetAlignmentMarkLines { document: Document::A, number: 1, lines: 1..9 }).unwrap();
    let HostMessage::Response(response) = next_message(&client) else {
        panic!("expected a response")
    };
    assert_eq!(response.id, id);
    assert_eq!(response.result.unwrap_err().kind, ErrorKind::InvalidRequest);

    drop(client);
    host.join().unwrap();
}


#[test]
fn the_function_around_a_line_is_marked_through_the_protocol() {
    let dir = temp_dir("function-mark");
    let a = write(&dir, "a.cpp", "int x;

int f()
{
    return 0;
}
");
    let b = write(&dir, "b.cpp", "int x;
");
    let (mut client, host) = start();
    let id = client.send(Command::Open(OpenFiles { a, b, ..OpenFiles::default() })).unwrap();
    expect_snapshot(&client);
    expect_ok(&client, id);

    let id = client.send(Command::MarkFunctionAlignment { document: Document::A, line: 5, language: "C++".to_string() }).unwrap();
    let delta = expect_delta(&client);
    let Change::AlignmentsChanged(alignments) = delta.change else {
        panic!("expected the marks")
    };
    assert_eq!(alignments.marks.iter().map(|mark| mark.lines.clone()).collect::<Vec<_>>(), [2..6]);
    expect_ok(&client, id);

    for (line, language) in [(0, "C++"), (2, "Plain Text")] {
        let id = client.send(Command::MarkFunctionAlignment { document: Document::A, line, language: language.to_string() }).unwrap();
        let HostMessage::Response(response) = next_message(&client) else {
            panic!("expected a response")
        };
        assert_eq!(response.id, id);
        assert_eq!(response.result.unwrap_err().kind, ErrorKind::InvalidRequest);
    }

    drop(client);
    host.join().unwrap();
}


#[test]
fn alignment_marks_arrive_as_deltas_and_apply_answers_with_a_snapshot() {
    let dir = temp_dir("alignment");
    let a = write(&dir, "a.txt", "Bar\nBaz\n");
    let b = write(&dir, "b.txt", "Bar\nFoo\nBaz\n");
    let c = write(&dir, "c.txt", "Bar\nQux\nBaz\n");
    let (mut client, host) = start();
    let id = client
        .send(Command::Open(OpenFiles {
            a,
            b,
            c: Some(c),
            ..OpenFiles::default()
        }))
        .unwrap();
    let snapshot = expect_snapshot(&client);
    assert_eq!(snapshot.alignments, Alignments::default());
    expect_ok(&client, id);

    let marks = [
        (Document::A, 1..1),
        (Document::A, 1..1),
        (Document::B, 1..2),
        (Document::B, 2..2),
        (Document::C, 1..1),
        (Document::C, 1..2),
    ];
    for (index, (document, lines)) in marks.into_iter().enumerate() {
        let id = client.send(Command::MarkAlignment { document, lines }).unwrap();
        let delta = expect_delta(&client);
        assert_eq!(delta.revision, Revision(snapshot.revision.0 + index as u64 + 1));
        assert_eq!(delta.cause, Some(id.clone()));
        let Change::AlignmentsChanged(alignments) = delta.change else {
            panic!("expected the marks")
        };
        assert_eq!(alignments.marks.len(), index + 1);
        assert!(alignments.changed || index < 5);
        expect_ok(&client, id);
    }

    let id = client
        .send(Command::SetChoice {
            base: Revision(snapshot.revision.0 + 6),
            region: 1,
            choice: Choice::Hunks(vec![Document::B]),
        })
        .unwrap();
    expect_delta(&client);
    expect_ok(&client, id);

    let id = client.send(Command::ApplyAlignments { confirmed: false }).unwrap();
    let HostMessage::Response(response) = next_message(&client) else {
        panic!("expected a response")
    };
    assert_eq!(response.id, id);
    assert_eq!(response.result.unwrap_err().kind, ErrorKind::NeedsConfirmation);

    let id = client.send(Command::ApplyAlignments { confirmed: true }).unwrap();
    let snapshot = expect_snapshot(&client);
    let statuses: Vec<RegionStatus> = snapshot.comparison.regions.iter().map(|region| region.status.clone()).collect();
    assert_eq!(
        statuses,
        [
            RegionStatus::Merge(MergeStatus::Unchanged),
            RegionStatus::Merge(MergeStatus::ChangedInB),
            RegionStatus::Merge(MergeStatus::ChangedInC),
            RegionStatus::Merge(MergeStatus::Unchanged)
        ]
    );
    assert_eq!(snapshot.output.unwrap().text, "Bar\nFoo\nQux\nBaz\n");
    assert!(!snapshot.alignments.changed);
    assert!(snapshot.alignments.marks.iter().all(|mark| mark.status == MarkStatus::Applied));
    expect_ok(&client, id);

    let id = client.send(Command::ApplyAlignments { confirmed: false }).unwrap();
    expect_ok(&client, id);

    let id = client.send(Command::ClearAlignmentMarks).unwrap();
    let delta = expect_delta(&client);
    assert_eq!(delta.change, Change::AlignmentsChanged(Alignments { marks: Vec::new(), changed: true, ..Alignments::default() }));
    expect_ok(&client, id);
    let id = client.send(Command::ClearAlignmentMarks).unwrap();
    expect_ok(&client, id);

    drop(client);
    host.join().unwrap();
}


#[test]
fn insets_ask_where_to_show_them_and_can_be_placed_again() {
    let dir = temp_dir("inset");
    let a = write(&dir, "a.txt", "a\nb\n");
    let b = write(&dir, "b.txt", "b\na\n");
    let c = write(&dir, "c.txt", "a\nb\n");
    let (mut client, host) = start();
    let id = client
        .send(Command::Open(OpenFiles {
            a,
            b,
            c: Some(c),
            ..OpenFiles::default()
        }))
        .unwrap();
    expect_snapshot(&client);
    expect_ok(&client, id);

    let marks = [
        (Document::A, 0..1),
        (Document::A, 1..2),
        (Document::B, 1..2),
        (Document::B, 0..1),
        (Document::C, 0..1),
        (Document::C, 1..2),
    ];
    let mut asked = Vec::new();
    for (document, lines) in marks {
        let id = client.send(Command::MarkAlignment { document, lines }).unwrap();
        let Change::AlignmentsChanged(alignments) = expect_delta(&client).change else {
            panic!("expected the marks")
        };
        asked.push(alignments.ask);
        expect_ok(&client, id);
    }
    assert_eq!(asked, [None, None, None, None, None, Some(2)]);

    let id = client.send(Command::PlaceAlignment { number: 2, slot: 1 }).unwrap();
    let Change::AlignmentsChanged(alignments) = expect_delta(&client).change else {
        panic!("expected the marks")
    };
    assert_eq!(alignments.ask, None);
    assert_eq!(alignments.insets.len(), 2);
    assert_eq!(alignments.insets.iter().find(|choice| choice.number == 2).unwrap().current, 1);
    assert!(alignments.changed);
    expect_ok(&client, id);

    let id = client.send(Command::PlaceAlignment { number: 7, slot: 0 }).unwrap();
    let HostMessage::Response(response) = next_message(&client) else {
        panic!("expected a response")
    };
    assert_eq!(response.id, id);
    assert_eq!(response.result.unwrap_err().kind, ErrorKind::InvalidRequest);

    let id = client.send(Command::ApplyAlignments { confirmed: true }).unwrap();
    let snapshot = expect_snapshot(&client);
    assert_eq!(snapshot.output.unwrap().text, "a\nb\n");
    let hunks: Vec<_> = snapshot.comparison.regions.iter().map(|region| region.hunks.clone()).collect();
    assert_eq!(hunks, [vec![0..1, 1..2, 0..1], vec![1..2, 0..1, 1..2]]);
    assert!(snapshot.alignments.marks.iter().filter(|mark| mark.is_moved()).all(|mark| mark.document == Document::B));
    expect_ok(&client, id);

    drop(client);
    host.join().unwrap();
}

#[test]
fn fold_ranges_are_found_for_every_document_asked_without_a_new_revision() {
    let dir = temp_dir("fold-ranges");
    let a = write(&dir, "a.cpp", "int f() {\n    return 0;\n}\n");
    let b = write(&dir, "b.cpp", "int g() {\n    int x = 1;\n    return x;\n}\n");
    let (mut client, host) = start();

    let id = client
        .send(Command::Open(OpenFiles {
            a,
            b,
            output: Some(dir.join("out.cpp")),
            ..OpenFiles::default()
        }))
        .unwrap();
    let snapshot = expect_snapshot(&client);
    expect_ok(&client, id);

    let id = client
        .send(Command::FindFoldRanges {
            language: "C++".to_string(),
            documents: vec![Document::B, Document::C, Document::D],
        })
        .unwrap();
    let HostMessage::Event(Event::FoldRanges(found)) = next_message(&client) else {
        panic!("expected fold ranges");
    };
    expect_ok(&client, id.clone());
    assert_eq!(found.cause, Some(id));
    assert_eq!(found.revision, snapshot.revision);
    assert_eq!(found.documents.len(), 2);
    assert_eq!(found.documents[0], (Document::B, vec![0..4]));
    assert_eq!(found.documents[1].0, Document::D);

    drop(client);
    host.join().unwrap();
}


#[test]
fn syntax_highlights_are_found_for_every_document_asked_without_a_new_revision() {
    let dir = temp_dir("syntax-highlights");
    let a = write(&dir, "a.rs", "// hi\nfn f() -> i32 { 1 }\n");
    let b = write(&dir, "b.rs", "fn g() -> i32 { 2 }\n");
    let (mut client, host) = start();

    let id = client
        .send(Command::Open(OpenFiles {
            a,
            b,
            output: Some(dir.join("out.rs")),
            ..OpenFiles::default()
        }))
        .unwrap();
    let snapshot = expect_snapshot(&client);
    expect_ok(&client, id);

    let id = client
        .send(Command::FindSyntaxHighlights {
            language: "Rust".to_string(),
            documents: vec![Document::A, Document::C, Document::D],
        })
        .unwrap();
    let HostMessage::Event(Event::SyntaxHighlights(found)) = next_message(&client) else {
        panic!("expected syntax highlights");
    };
    expect_ok(&client, id.clone());
    assert_eq!(found.cause, Some(id));
    assert_eq!(found.revision, snapshot.revision);
    assert_eq!(found.documents.len(), 2);
    assert_eq!(found.documents[0].0, Document::A);
    assert_eq!(found.documents[0].1.lines.len(), 2);
    assert!(!found.documents[0].1.line(0).is_empty());
    assert!(!found.documents[0].1.line(1).is_empty());
    assert_eq!(found.documents[1].0, Document::D);

    drop(client);
    host.join().unwrap();
}


#[test]
fn scopes_are_found_for_tree_sitter_and_indentation_languages_without_a_new_revision() {
    let dir = temp_dir("scopes");
    let a = write(&dir, "a.cpp", "// comment\nstruct S {\n    void f() {\n        if (x) {\n            a();\n        } else {\n            b();\n        }\n    }\n};\n");
    let b = write(&dir, "b.cpp", "server:\n  host: localhost\n  port: 8080\n");
    let (mut client, host) = start();

    let id = client
        .send(Command::Open(OpenFiles {
            a,
            b,
            output: Some(dir.join("out.cpp")),
            ..OpenFiles::default()
        }))
        .unwrap();
    let snapshot = expect_snapshot(&client);
    expect_ok(&client, id);

    let id = client
        .send(Command::FindScopes {
            language: "C++".to_string(),
            documents: vec![Document::A, Document::C, Document::D],
        })
        .unwrap();
    let HostMessage::Event(Event::Scopes(found)) = next_message(&client) else {
        panic!("expected scopes");
    };
    expect_ok(&client, id.clone());
    assert_eq!(found.cause, Some(id));
    assert_eq!(found.revision, snapshot.revision);
    assert_eq!(found.documents.len(), 2);
    assert_eq!(found.documents[0], (Document::A, vec![1..10, 2..9, 3..6, 5..8]));
    assert_eq!(found.documents[1].0, Document::D);

    let id = client
        .send(Command::FindScopes {
            language: "YAML".to_string(),
            documents: vec![Document::B],
        })
        .unwrap();
    let HostMessage::Event(Event::Scopes(found)) = next_message(&client) else {
        panic!("expected indentation scopes");
    };
    expect_ok(&client, id.clone());
    assert_eq!(found.cause, Some(id));
    assert_eq!(found.revision, snapshot.revision);
    assert_eq!(found.documents, vec![(Document::B, vec![0..3])]);

    drop(client);
    host.join().unwrap();
}


/// Comparison engine that delegates to `BuiltinEngine`, optionally blocking on `compare` until canceled after reporting progress.
struct SlowEngine {
    block_from_call: usize,
    calls: AtomicUsize,
    entered: Arc<AtomicBool>,
}


impl SlowEngine {
    fn new(block_from_call: usize) -> (Self, Arc<AtomicBool>) {
        let entered = Arc::new(AtomicBool::new(false));
        (
            Self {
                block_from_call,
                calls: AtomicUsize::new(0),
                entered: entered.clone(),
            },
            entered,
        )
    }
}


impl ComparisonEngine for SlowEngine {
    fn capabilities(&self) -> EngineCapabilities {
        EngineCapabilities {
            id: "slow-test".to_string(),
            ..kdiff4_core::BuiltinEngine.capabilities()
        }
    }

    fn compare(&self, input: &CompareInput<'_>, job: &Job<'_>) -> Result<Comparison, EngineError> {
        let call = self.calls.fetch_add(1, Ordering::SeqCst);
        if call >= self.block_from_call {
            self.entered.store(true, Ordering::Release);
            job.report(1, 4);
            let deadline = Instant::now() + Duration::from_secs(5);
            while Instant::now() < deadline {
                job.check_canceled()?;
                std::thread::sleep(Duration::from_millis(2));
            }
            return Err(EngineError::Failed("timed out waiting for cancel".to_string()));
        }
        kdiff4_core::BuiltinEngine.compare(input, job)
    }

    fn classify(&self, hunks: &[SourceLines<'_>]) -> Result<RegionStatus, EngineError> {
        kdiff4_core::BuiltinEngine.classify(hunks)
    }

    fn char_diff(&self, row: &[Option<&str>], options: &ComparisonOptions) -> Result<CharDiff, EngineError> {
        kdiff4_core::BuiltinEngine.char_diff(row, options)
    }
}


#[test]
fn slow_open_reports_progress_and_can_be_canceled() {
    let dir = temp_dir("slow-open-cancel");
    let a = write(&dir, "a.txt", "one\n");
    let b = write(&dir, "b.txt", "two\n");
    let (engine, _entered) = SlowEngine::new(0);
    let registry = kdiff4_core::EngineRegistry::with_default(Box::new(engine));
    let (mut client, endpoint) = in_process();
    let host = kdiff4_core::spawn_host_with_registry(endpoint, registry).unwrap();

    let open_id = client.send(Command::Open(OpenFiles { a, b, ..OpenFiles::default() })).unwrap();
    let HostMessage::Event(Event::Progress(progress)) = next_raw_message(&client) else {
        panic!("expected progress event from slow open");
    };
    assert_eq!(progress.cause, Some(open_id.clone()));
    assert_eq!(progress.job, JobKind::Open);
    assert_eq!((progress.done, progress.total), (1, 4));

    let cancel_id = client.send(Command::Cancel).unwrap();
    let mut saw_cancel_ok = false;
    let mut saw_open_canceled = false;
    while !saw_cancel_ok || !saw_open_canceled {
        match next_raw_message(&client) {
            HostMessage::Event(Event::Progress(_)) => {}
            HostMessage::Response(Response { id, result }) if id == cancel_id => {
                assert_eq!(result, Ok(()));
                saw_cancel_ok = true;
            }
            HostMessage::Response(Response { id, result }) if id == open_id => {
                assert_eq!(result.unwrap_err().kind, ErrorKind::Canceled);
                saw_open_canceled = true;
            }
            other => panic!("unexpected message: {other:?}"),
        }
    }

    drop(client);
    host.join().unwrap();
}


/// Compares like the built-in engine the first time and panics after that.
struct PanicOnRecompareEngine {
    calls: AtomicUsize,
}


impl ComparisonEngine for PanicOnRecompareEngine {
    fn capabilities(&self) -> EngineCapabilities {
        kdiff4_core::BuiltinEngine.capabilities()
    }

    fn compare(&self, input: &CompareInput<'_>, job: &Job<'_>) -> Result<Comparison, EngineError> {
        assert_eq!(self.calls.fetch_add(1, Ordering::SeqCst), 0, "broken on purpose");
        kdiff4_core::BuiltinEngine.compare(input, job)
    }

    fn classify(&self, hunks: &[SourceLines<'_>]) -> Result<RegionStatus, EngineError> {
        kdiff4_core::BuiltinEngine.classify(hunks)
    }

    fn char_diff(&self, row: &[Option<&str>], options: &ComparisonOptions) -> Result<CharDiff, EngineError> {
        kdiff4_core::BuiltinEngine.char_diff(row, options)
    }
}


#[test]
fn panicking_reload_reports_an_error_and_keeps_the_session() {
    let dir = temp_dir("reload-panics");
    let a = write(&dir, "a.txt", "original-a\n");
    let b = write(&dir, "b.txt", "original-b\n");
    let registry = kdiff4_core::EngineRegistry::with_default(Box::new(PanicOnRecompareEngine { calls: AtomicUsize::new(0) }));
    let (mut client, endpoint) = in_process();
    let host = kdiff4_core::spawn_host_with_registry(endpoint, registry).unwrap();
    let open_id = client.send(Command::Open(OpenFiles { a, b, output: Some(dir.join("out.txt")), ..OpenFiles::default() })).unwrap();
    let initial = expect_snapshot(&client);
    expect_ok(&client, open_id);

    let reload_id = client.send(Command::Reload { confirmed: true }).unwrap();
    let HostMessage::Response(Response { id, result }) = next_message(&client) else {
        panic!("expected the response to the reload");
    };
    assert_eq!(id, reload_id);
    assert_eq!(result.unwrap_err().kind, ErrorKind::Engine);

    let resync_id = client.send(Command::Resync).unwrap();
    assert_eq!(expect_snapshot(&client), initial);
    expect_ok(&client, resync_id);
    drop(client);
    host.join().unwrap();
}


#[test]
fn canceled_reload_leaves_session_unchanged_and_runs_queued_commands_in_order() {
    let dir = temp_dir("reload-cancel-queue");
    let a = write(&dir, "a.txt", "original-a\n");
    let b = write(&dir, "b.txt", "original-b\n");
    let out = dir.join("out.txt");
    let (engine, _entered) = SlowEngine::new(1);
    let registry = kdiff4_core::EngineRegistry::with_default(Box::new(engine));
    let (mut client, endpoint) = in_process();
    let host = kdiff4_core::spawn_host_with_registry(endpoint, registry).unwrap();

    let open_id = client
        .send(Command::Open(OpenFiles {
            a: a.clone(),
            b,
            output: Some(out),
            ..OpenFiles::default()
        }))
        .unwrap();
    let initial = expect_snapshot(&client);
    expect_ok(&client, open_id);
    assert_eq!(initial.documents[0].line(0), "original-a");

    write(&dir, "a.txt", "updated-a\n");
    let reload_id = client.send(Command::Reload { confirmed: true }).unwrap();
    let HostMessage::Event(Event::Progress(progress)) = next_raw_message(&client) else {
        panic!("expected progress event from slow reload");
    };
    assert_eq!(progress.cause, Some(reload_id.clone()));
    assert_eq!(progress.job, JobKind::Reload);

    let new_out = dir.join("renamed.txt");
    let path_id = client.send(Command::SetOutputPath(Some(new_out.clone()))).unwrap();
    let cancel_id = client.send(Command::Cancel).unwrap();

    let mut events = Vec::new();
    let mut responses = Vec::new();
    while responses.len() < 3 {
        match next_raw_message(&client) {
            HostMessage::Event(Event::Progress(_)) => {}
            HostMessage::Event(event) => events.push(event),
            HostMessage::Response(response) => responses.push(response),
        }
    }
    let cancel_resp = responses.iter().find(|r| r.id == cancel_id).unwrap();
    assert_eq!(cancel_resp.result, Ok(()));
    let reload_resp = responses.iter().find(|r| r.id == reload_id).unwrap();
    assert_eq!(reload_resp.result.as_ref().unwrap_err().kind, ErrorKind::Canceled);
    let path_resp = responses.iter().find(|r| r.id == path_id).unwrap();
    assert_eq!(path_resp.result, Ok(()));
    assert!(events.iter().any(|event| matches!(event, Event::Delta(Delta { change: Change::OutputPathChanged(Some(path)), .. }) if *path == new_out)));

    let resync_id = client.send(Command::Resync).unwrap();
    let snapshot = expect_snapshot(&client);
    expect_ok(&client, resync_id);
    assert_eq!(snapshot.documents[0].line(0), "original-a", "canceled reload must leave session text unchanged");
    assert_eq!(snapshot.output.unwrap().path, Some(new_out));

    drop(client);
    host.join().unwrap();
}


#[test]
fn client_disconnect_cancels_running_job_and_stops_host_cleanly() {
    let dir = temp_dir("disconnect-cancel");
    let a = write(&dir, "a.txt", "a\n");
    let b = write(&dir, "b.txt", "b\n");
    let (engine, entered) = SlowEngine::new(0);
    let registry = kdiff4_core::EngineRegistry::with_default(Box::new(engine));
    let (mut client, endpoint) = in_process();
    let host = kdiff4_core::spawn_host_with_registry(endpoint, registry).unwrap();

    let _ = client.send(Command::Open(OpenFiles { a, b, ..OpenFiles::default() })).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while !entered.load(Ordering::Acquire) {
        assert!(Instant::now() < deadline, "slow engine never started");
        std::thread::sleep(Duration::from_millis(2));
    }
    let started = Instant::now();
    drop(client);
    host.join().unwrap();
    assert!(started.elapsed() < Duration::from_secs(2), "host should cancel and join promptly on disconnect");
}


#[test]
fn large_comparison_streams_char_diffs_in_background_after_snapshot() {
    let dir = temp_dir("lazy-char-diffs");
    let count = kdiff4_core::INLINE_CHAR_DIFF_ROWS + 60;
    let a_text: String = (0..count).map(|i| format!("line {i} alpha\n")).collect();
    let b_text: String = (0..count).map(|i| format!("line {i} beta\n")).collect();
    let a = write(&dir, "a.txt", &a_text);
    let b = write(&dir, "b.txt", &b_text);
    let (mut client, host) = start();

    let id = client.send(Command::Open(OpenFiles { a, b, ..OpenFiles::default() })).unwrap();
    let snapshot = expect_snapshot(&client);
    expect_ok(&client, id);
    assert!(snapshot.char_diffs[0].lines.iter().all(Vec::is_empty), "snapshot arrives immediately before background char diffs");

    let mut received_a = vec![false; count];
    let mut chunks = 0usize;
    let mut complete = false;
    while !complete {
        match next_message(&client) {
            HostMessage::Event(Event::CharDiffs(update)) => {
                assert_eq!(update.snapshot_revision, snapshot.revision);
                chunks += 1;
                for (document, entries) in update.documents {
                    if document == Document::A {
                        for (line, runs) in entries {
                            assert!(!runs.is_empty());
                            received_a[line] = true;
                        }
                    }
                }
                complete = update.complete;
            }
            other => panic!("expected Event::CharDiffs, got {other:?}"),
        }
    }
    assert!(chunks >= 2, "large comparison streams in multiple chunks");
    assert!(received_a.iter().all(|seen| *seen), "every differing line receives char diffs");

    let resync_id = client.send(Command::Resync).unwrap();
    let resynced = expect_snapshot(&client);
    expect_ok(&client, resync_id);
    assert!(resynced.char_diffs[0].lines.iter().all(|runs| !runs.is_empty()), "host merged completed char diffs into session for resync");

    drop(client);
    host.join().unwrap();
}


struct SlowCharDiffEngine {
    delay_ms: u64,
    char_diff_calls: Arc<AtomicUsize>,
}


impl ComparisonEngine for SlowCharDiffEngine {
    fn capabilities(&self) -> EngineCapabilities {
        EngineCapabilities {
            id: "slow-char-diff".to_string(),
            ..kdiff4_core::BuiltinEngine.capabilities()
        }
    }

    fn compare(&self, input: &CompareInput<'_>, job: &Job<'_>) -> Result<Comparison, EngineError> {
        kdiff4_core::BuiltinEngine.compare(input, job)
    }

    fn classify(&self, hunks: &[SourceLines<'_>]) -> Result<RegionStatus, EngineError> {
        kdiff4_core::BuiltinEngine.classify(hunks)
    }

    fn char_diff(&self, row: &[Option<&str>], options: &ComparisonOptions) -> Result<CharDiff, EngineError> {
        self.char_diff_calls.fetch_add(1, Ordering::SeqCst);
        std::thread::sleep(Duration::from_millis(self.delay_ms));
        kdiff4_core::BuiltinEngine.char_diff(row, options)
    }
}


#[test]
fn new_comparison_cancels_stale_background_char_diffs() {
    let dir = temp_dir("cancel-stale-char-diffs");
    let count = kdiff4_core::INLINE_CHAR_DIFF_ROWS + 80;
    let a_text: String = (0..count).map(|i| format!("row {i} left\n")).collect();
    let b_text: String = (0..count).map(|i| format!("row {i} right\n")).collect();
    let a = write(&dir, "a.txt", &a_text);
    let b = write(&dir, "b.txt", &b_text);
    let calls = Arc::new(AtomicUsize::new(0));
    let engine = SlowCharDiffEngine {
        delay_ms: 2,
        char_diff_calls: calls.clone(),
    };
    let registry = kdiff4_core::EngineRegistry::with_default(Box::new(engine));
    let (mut client, endpoint) = in_process();
    let host = kdiff4_core::spawn_host_with_registry(endpoint, registry).unwrap();

    let open1 = client.send(Command::Open(OpenFiles { a: a.clone(), b: b.clone(), ..OpenFiles::default() })).unwrap();
    let snap1 = expect_snapshot(&client);
    expect_ok(&client, open1);
    assert!(snap1.char_diffs[0].lines.iter().all(Vec::is_empty));

    // Replace with a tiny 2-line file while the 336-line background char-diff pass is still running.
    let small_a = write(&dir, "small_a.txt", "one\n");
    let small_b = write(&dir, "small_b.txt", "two\n");
    let open2 = client.send(Command::Open(OpenFiles { a: small_a, b: small_b, ..OpenFiles::default() })).unwrap();
    let mut got_snap2 = None;
    loop {
        match next_message(&client) {
            HostMessage::Event(Event::CharDiffs(update)) => {
                assert_eq!(update.snapshot_revision, snap1.revision);
            }
            HostMessage::Event(Event::Snapshot(snapshot)) => {
                got_snap2 = Some(snapshot);
            }
            HostMessage::Response(Response { id, result }) if id == open2 => {
                assert_eq!(result, Ok(()));
                break;
            }
            other => panic!("unexpected message: {other:?}"),
        }
    }
    let snap2 = got_snap2.expect("second open must send a snapshot");
    assert_eq!(snap2.documents[0].line(0), "one");
    assert!(!snap2.char_diffs[0].lines[0].is_empty(), "small replacement computes char diffs inline");
    assert!(calls.load(Ordering::SeqCst) < count, "background char-diff pass was canceled before finishing all {count} rows");

    drop(client);
    host.join().unwrap();
}
