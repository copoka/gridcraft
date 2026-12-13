//! TASK §8 at the top of the stack: the ten-thousand-row workbook lives in a socket room.
//!
//! The adapter's `big_workbook` case measures the replicas in one process; this one puts the same
//! workbook through the relay and the WebSocket transport. One editor seeds three sheets of ten
//! thousand rows — `Data` (numbers, text, three formulas a row), `Calc` (three cross-sheet formulas
//! a row plus two dynamic arrays) and `Log` (plain values) — as one change set, so the seed itself
//! crosses in parts. A second editor joins below the compaction point and receives the room as a
//! snapshot split into frames plus the retained tail. Both then paste large blocks on each other's
//! sheets and read them back, one drops its link and catches up on the sets it missed, a late peer
//! joins the compacted room and assembles the same workbook, and the committing replica writes the
//! room's `.xlsx`.
//!
//! When `CRAFT_XLSX_OPEN=1` is also set, LibreOffice reads that commit: every cell of every sheet
//! is compared with the replica's own values and formulas, so the third-party reading is checked
//! at this size too, not only on the small workbook `crates/collab-adapter/tests/xlsx_open.rs`
//! commits.
//!
//! Both env gates are the operator's: without `CRAFT_BIG_WORKBOOK=1` a plain `cargo test` returns
//! at once and says it skipped, and the third-party phase is skipped without `CRAFT_XLSX_OPEN=1`.

#![allow(clippy::disallowed_methods)] // a native-only measurement: the clock, files and processes

use std::fs;
use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

use craft_live::{Body, DocumentId, Join, Role, Scope, Sequence, Session, SessionId};
use gridcraft_collab_adapter::{CHANGE_SCOPE, CellInput, Op, Replica, SheetKey};
use gridcraft_collab_server::{RemoteSession, command_tail};
use gridcraft_core::{CellRef, Value};

use super::{join, start_with_part, token};

const ROWS: u32 = 10_000;
/// The relay's default part payload, for snapshots and change sets alike (`crates/collab-server`).
const PART: usize = 4 * 1024 * 1024;
/// LibreOffice's Calc CSV filter: field separator `,`, text delimiter `"`, UTF-8, first line 1,
/// native format codes, no language override, as shown (values), every sheet (`-1`).
const CSV_VALUES: &str = "csv:Text - txt - csv (StarCalc):44,34,76,1,,0,false,true,false,false,false,-1";
/// The same filter with the cell formulas exported instead of their values.
const CSV_FORMULAS: &str = "csv:Text - txt - csv (StarCalc):44,34,76,1,,0,false,false,false,true,false,-1";

fn cell(sheet: SheetKey, row: u32, col: u32, input: &str) -> Op {
    Op::Cell { sheet, at: CellRef::new(row, col), input: CellInput::Auto(input.to_owned()) }
}

/// §8's workbook as the one change set a room's first editor publishes: the two extra sheets, then
/// every cell of the three of them.
fn seed_ops(data: SheetKey, calc: SheetKey, log: SheetKey) -> Vec<Op> {
    let mut ops = vec![
        Op::RenameSheet { sheet: data, name: "Data".into() },
        Op::AddSheet { key: calc, name: "Calc".into() },
        Op::AddSheet { key: log, name: "Log".into() },
    ];
    for (col, name) in ["id", "amount", "gross", "label", "delta", "factor", "double", "tag", "weight", "next"].iter().enumerate() {
        ops.push(cell(data, 0, col as u32, name));
    }
    for row in 1..=ROWS {
        let at = row + 1;
        ops.push(cell(data, row, 0, &row.to_string()));
        ops.push(cell(data, row, 1, &(row * 37 % 1000 + 1).to_string()));
        ops.push(cell(data, row, 2, &format!("=B{at}*1.1")));
        ops.push(cell(data, row, 3, &format!("item-{row}")));
        ops.push(cell(data, row, 4, &format!("=C{at}-B{at}")));
        ops.push(cell(data, row, 5, &(row % 97).to_string()));
        ops.push(cell(data, row, 6, &format!("=F{at}*2")));
        ops.push(cell(data, row, 7, &format!("cat-{}", row % 23)));
        ops.push(cell(data, row, 8, &((row as f64) * 0.5).to_string()));
        ops.push(cell(data, row, 9, &format!("=I{at}+1")));
        ops.push(cell(calc, row, 0, &format!("=Data!A{at}*2")));
        ops.push(cell(calc, row, 1, &format!("=Data!B{at}+Data!E{at}")));
        ops.push(cell(calc, row, 2, &(row % 13).to_string()));
        ops.push(cell(calc, row, 3, &format!("calc-{row}")));
        ops.push(cell(calc, row, 4, &((row as f64).sqrt()).to_string()));
        ops.push(cell(calc, row, 5, &format!("=E{at}*2")));
        for col in 0..10u32 {
            let input =
                if col % 2 == 0 { ((row as f64) * (col as f64 + 1.0) % 997.0).to_string() } else { format!("log-{row}-{col}") };
            ops.push(cell(log, row, col, &input));
        }
    }
    // Two dynamic arrays away from the used columns: 2 000 spilled cells and a 1 000-cell array
    // read of `Data`'s amounts.
    ops.push(cell(calc, 1, 7, "=SEQUENCE(1000,2)"));
    ops.push(cell(calc, 1, 9, "=Data!B2:B1001"));
    ops
}

fn ms(duration: Duration) -> f64 {
    duration.as_secs_f64() * 1000.0
}

/// Read the sets this peer has not seen, apply them, and report what the catch-up cost. The
/// subscription is the transport's own, so a poll mints no session.
fn catch_up(client: &RemoteSession, document: &DocumentId, session: &SessionId, after: u64, replica: &mut Replica) -> (usize, Duration) {
    let started = Instant::now();
    let tail = client.subscribe(document, session, Sequence(after)).expect("the peer subscribes");
    replica.apply_entries(&command_tail(&tail)).expect("the tail applies");
    (tail.len(), started.elapsed())
}

/// The assembled snapshot's bytes in a join or tail reply: the transport splits a large snapshot
/// into `GCSP` frames and the client assembles them into one entry before the adapter sees it.
fn snapshot_frame(tail: &[craft_live::Entry]) -> Option<&[u8]> {
    tail.first().and_then(|entry| match &entry.body {
        Body::Frame(frame) if gridcraft_collab_adapter::Snapshot::decode(frame.bytes()).is_some() => Some(frame.bytes()),
        _ => None,
    })
}

fn convert(profile: &Path, filter: &str, file: &Path, out: &Path) {
    fs::create_dir_all(out).expect("an output directory");
    let user = format!("-env:UserInstallation=file://{}", profile.display());
    let started = Instant::now();
    let status = Command::new("soffice")
        .args(["--headless", "--norestore", &user, "--convert-to", filter])
        .arg("--outdir")
        .arg(out)
        .arg(file)
        .status()
        .expect("LibreOffice runs; set CRAFT_XLSX_OPEN=1 only on a host that has it");
    assert!(status.success(), "LibreOffice converted {filter:?} in {:?}", started.elapsed());
}

/// One CSV line, split on `,` with `"` quoting and `""` as one quote inside a field.
fn fields(line: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quoted = false;
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '"' if quoted => {
                if chars.peek() == Some(&'"') {
                    cur.push('"');
                    chars.next();
                } else {
                    quoted = false;
                }
            }
            '"' => quoted = true,
            ',' if !quoted => out.push(std::mem::take(&mut cur)),
            _ => cur.push(c),
        }
    }
    out.push(cur);
    out
}

fn read_csv(path: &Path) -> Vec<Vec<String>> {
    let body = fs::read_to_string(path).unwrap_or_else(|error| panic!("{}: {error}", path.display()));
    body.lines().map(fields).collect()
}

fn field(rows: &[Vec<String>], row: u32, col: u32) -> &str {
    rows.get(row as usize).and_then(|fields| fields.get(col as usize)).map(String::as_str).unwrap_or("")
}

/// `=Data!B2` from the replica and `=$Data.B2` from LibreOffice's export are the same formula.
/// An array formula arrives in braces with its future function spelled `_xlfn.sequence`, and the
/// formula language is case-insensitive, so both sides are compared without those marks.
fn normalize_formula(text: &str, sheets: &[String]) -> String {
    let mut out = text.trim().replace(['{', '}'], "");
    out = out.trim_start_matches('=').replace('$', "");
    for name in sheets {
        out = out.replace(&format!("{name}."), &format!("{name}!"));
    }
    out.replace("_xlfn.", "").to_lowercase()
}

fn approx(actual: &str, expected: f64) -> bool {
    actual.trim().parse::<f64>().is_ok_and(|value| (value - expected).abs() <= 1e-9 * expected.abs().max(1.0))
}

/// A cell the case expects to hold a number, read with the value the replica holds.
fn number(replica: &Replica, sheet: SheetKey, at: &str) -> f64 {
    match replica.value(sheet, at) {
        Some(Value::Number(value)) => value,
        other => panic!("{at}: expected a number, found {other:?}"),
    }
}

/// Every cell of every sheet, read back from LibreOffice's two exports and compared with the
/// replica that committed it. The two dynamic-array anchors are named by address: LibreOffice 24.2
/// predates `SEQUENCE` and computes no array, so their formula text is compared and their value is
/// not — the spill itself is compared in the room above.
fn compare_the_commit(
    replica: &Replica,
    names: &[String],
    values: &[Vec<Vec<String>>],
    texts: &[Vec<Vec<String>>],
    anchors: &[&str],
) -> (usize, usize) {
    let (mut compared, mut formulas) = (0usize, 0usize);
    for (index, sheet) in replica.workbook().sheets.iter().enumerate() {
        for (at, cell) in sheet.cells.iter() {
            let shown = field(&values[index], at.row, at.col);
            let exported = field(&texts[index], at.row, at.col);
            if let Some(declared) = cell.formula.as_ref() {
                formulas += 1;
                assert_eq!(
                    normalize_formula(exported, names),
                    normalize_formula(&declared.text, names),
                    "{} at {}: LibreOffice exported the room's formula",
                    sheet.name,
                    at.a1()
                );
            }
            if anchors.contains(&format!("{}!{}", sheet.name, at.a1()).as_str()) {
                compared += 1;
                continue;
            }
            match &cell.value {
                Value::Empty => assert!(shown.is_empty(), "{} at {}: the cell is empty", sheet.name, at.a1()),
                Value::Number(value) => {
                    assert!(approx(shown, *value), "{} at {}: LibreOffice read {shown:?}, the replica holds {value}", sheet.name, at.a1())
                }
                Value::Text(value) => {
                    assert_eq!(shown, value.as_ref(), "{} at {}: LibreOffice read the room's text", sheet.name, at.a1())
                }
                other => panic!("{} at {}: unsupported value {other:?} at this size", sheet.name, at.a1()),
            }
            compared += 1;
        }
    }
    (compared, formulas)
}

#[test]
#[allow(clippy::cognitive_complexity)] // one room, one reading order: the phases share the peers
#[allow(clippy::too_many_lines)] // the acceptance is one narrative and is read that way
fn the_ten_thousand_row_workbook_lives_in_a_socket_room() {
    if std::env::var("CRAFT_BIG_WORKBOOK").as_deref() != Ok("1") {
        eprintln!("skipped the big workbook in a room; set CRAFT_BIG_WORKBOOK=1 to measure it");
        return;
    }

    // A journal of one: the seed is compacted into the room's snapshot as soon as the next set
    // lands, so the second editor joins by a split snapshot and the retained tail, as a room that
    // has been open for a while serves it.
    let (server, document) = start_with_part("bigbook", 1, PART);
    let ann = RemoteSession::connect(&server.url(), &token("ann", "bigbook", Role::Edit, "s-ann"), document.clone()).expect("ann connects");
    let (ann_session, fresh) = join(&ann, &document, "ann", Join::New);
    assert!(fresh.is_empty(), "the room is fresh");
    let mut ann_replica = Replica::blank("ann", Role::Edit);
    assert_eq!(ann_replica.sheet_keys().len(), 1, "a blank replica holds the first sheet");
    let (data, calc, log) = (SheetKey(0), SheetKey(1), SheetKey(2));

    // --- the seed: the whole workbook in one set, above one transport part
    let seed = seed_ops(data, calc, log);
    let operations = seed.len();
    let started = Instant::now();
    let change = ann_replica.submit(&ann, &document, &ann_session, "ann", seed).expect("the relay sequences the seed");
    let seed_ms = ms(started.elapsed());
    assert_eq!(change.version, 1, "one seed, one version");
    assert_eq!(ann_replica.version(), 1);
    let seed_bytes = serde_json::to_vec(&change).expect("the seed encodes").len();
    assert!(seed_bytes > PART, "the seed crosses the link in parts ({seed_bytes} bytes)");

    // A second set moves the compaction point above the seed, so the seed is the snapshot.
    let started = Instant::now();
    ann_replica
        .submit(&ann, &document, &ann_session, "ann", vec![cell(data, 0, 10, "open")])
        .expect("the room moves past the seed");
    let compaction_ms = ms(started.elapsed());
    assert_eq!(ann_replica.version(), 2);
    assert_eq!(ann_replica.value(data, "K1"), Some(Value::text("open")), "the seed kept its sheets");
    assert_eq!(ann_replica.value(calc, "H2"), Some(Value::Number(1.0)), "the SEQUENCE array spills on the seed");
    assert_eq!(ann_replica.value(calc, "I1001"), Some(Value::Number(2000.0)), "the array fills its last spill cell");

    // --- the second editor joins below the compaction point: a split snapshot and the tail
    let bob = RemoteSession::connect(&server.url(), &token("bob", "bigbook", Role::Edit, "s-bob"), document.clone()).expect("bob connects");
    let (bob_session, tail) = join(&bob, &document, "bob", Join::After(Sequence(0)));
    let snapshot = snapshot_frame(&tail).expect("the join leads with the assembled snapshot");
    assert!(snapshot.len() > PART, "the snapshot does not fit one frame ({} bytes)", snapshot.len());
    let parts = snapshot.len().div_ceil(PART);
    assert_eq!(tail.len(), 2, "the split snapshot and the retained set");
    let started = Instant::now();
    let mut bob_replica = Replica::blank("bob", Role::Edit);
    bob_replica.apply_entries(&command_tail(&tail)).expect("the split snapshot and the set apply");
    let join_ms = ms(started.elapsed());
    assert_eq!(bob_replica.version(), 2, "the catch-up keeps the relay's position");
    assert_eq!(bob_replica.sheet_keys(), ann_replica.sheet_keys(), "both peers hold the same keys");
    for (sheet, at) in [(data, "A2"), (data, "J10001"), (calc, "A10001"), (calc, "H2"), (calc, "I1001"), (calc, "J2"), (log, "J10001")] {
        assert_eq!(bob_replica.value(sheet, at), ann_replica.value(sheet, at), "{at} at the join");
        assert_eq!(bob_replica.input_text(sheet, at), ann_replica.input_text(sheet, at), "{at}'s text at the join");
    }
    assert_eq!(bob_replica.value(data, "C10001"), ann_replica.value(data, "C10001"), "the last gross formula agrees");

    // --- both active: a mass paste of one sheet by each editor, read back by the other
    let ann_paste: Vec<Op> = (1..=200u32).flat_map(|row| (0..10u32).map(move |col| cell(log, row, col, &format!("ann-{row}-{col}")))).collect();
    let started = Instant::now();
    ann_replica.submit(&ann, &document, &ann_session, "ann", ann_paste).expect("ann's paste is sequenced");
    let ann_paste_ms = ms(started.elapsed());
    assert_eq!(ann_replica.version(), 3);
    let (arrived, bob_apply) = catch_up(&bob, &document, &bob_session, 2, &mut bob_replica);
    assert_eq!(arrived, 1, "one set carried the paste");
    assert_eq!(bob_replica.version(), 3);
    assert_eq!(bob_replica.value(log, "A201"), Some(Value::text("ann-200-0")), "the peer read ann's last pasted row");
    assert_eq!(bob_replica.value(log, "J2"), Some(Value::text("ann-1-9")), "the peer read ann's first pasted row");

    let bob_paste: Vec<Op> = (1..=1_000u32).map(|row| cell(data, row, 1, &(row * 3).to_string())).collect();
    let started = Instant::now();
    bob_replica.submit(&bob, &document, &bob_session, "bob", bob_paste).expect("bob's paste is sequenced");
    let bob_paste_ms = ms(started.elapsed());
    assert_eq!(bob_replica.version(), 4);
    let (arrived, ann_apply) = catch_up(&ann, &document, &ann_session, 3, &mut ann_replica);
    assert_eq!(arrived, 1, "one set carried the paste");
    assert_eq!(ann_replica.version(), 4);
    assert_eq!(ann_replica.value(data, "B2"), Some(Value::Number(3.0)), "the amount bob pasted reached ann");
    assert!((number(&ann_replica, data, "C2") - 3.3).abs() < 1e-9, "the dependent formula recalculated on ann");
    assert_eq!(ann_replica.value(data, "C1001"), bob_replica.value(data, "C1001"), "the last recalculated row agrees");
    assert_eq!(ann_replica.value(log, "A201"), Some(Value::text("ann-200-0")), "bob's paste left ann's sheet alone");
    // The room hands the author's own set back, as the app's feed does; the replica drops it as a
    // replay and the session's acknowledged position moves past it.
    let (echoed, _) = catch_up(&bob, &document, &bob_session, 3, &mut bob_replica);
    assert_eq!(echoed, 1, "the author's set comes back on the feed");
    assert_eq!(bob_replica.version(), 4, "a replay of the author's own set moves nothing");

    // --- the room's undo: an editor publishes the previous inputs as an ordinary set, which is
    // how the app's own history reaches the room. The peer's block is not in that set, so nothing
    // of ann's is reverted by bob's undo, and the dependent formulas follow on both replicas.
    let undo_paste: Vec<Op> = (1..=1_000u32).map(|row| cell(data, row, 1, &(row * 37 % 1000 + 1).to_string())).collect();
    let started = Instant::now();
    bob_replica.submit(&bob, &document, &bob_session, "bob", undo_paste).expect("bob's undo is sequenced");
    let undo_ms = ms(started.elapsed());
    assert_eq!(bob_replica.version(), 5);
    assert_eq!(bob_replica.value(data, "B2"), Some(Value::Number(38.0)), "the amount bob pasted came back");
    assert_eq!(bob_replica.value(log, "A201"), Some(Value::text("ann-200-0")), "ann's paste is not bob's to undo");
    let (arrived, ann_undo) = catch_up(&ann, &document, &ann_session, 4, &mut ann_replica);
    assert_eq!(arrived, 1, "one set carried the undo");
    assert_eq!(ann_replica.value(data, "B2"), Some(Value::Number(38.0)), "the undone amount reached the peer");
    assert!((number(&ann_replica, data, "C2") - 41.8).abs() < 1e-9, "the dependent formula followed the undo");
    assert_eq!(ann_replica.value(log, "A201"), Some(Value::text("ann-200-0")), "the undo left ann's block alone");
    let (_, _) = catch_up(&bob, &document, &bob_session, 4, &mut bob_replica);

    // --- a dropped link: bob goes away, ann keeps writing, bob's session resumes on the tail
    bob.reconnect().expect("bob's socket dials again");
    ann_replica
        .submit(&ann, &document, &ann_session, "ann", vec![cell(log, 1, 12, "late-1")])
        .expect("ann's set is sequenced while bob is away");
    assert_eq!(ann_replica.version(), 6);
    let started = Instant::now();
    let (_, resumed) = join(&bob, &document, "bob", Join::Session(bob_session.clone()));
    assert!(snapshot_frame(&resumed).is_none(), "the resume serves the retained tail, not a snapshot");
    bob_replica.apply_entries(&command_tail(&resumed)).expect("the reconnect hands back the set bob missed");
    let reconnect_ms = ms(started.elapsed());
    assert_eq!(bob_replica.version(), 6, "bob caught up to the room");
    assert_eq!(bob_replica.value(log, "M2"), Some(Value::text("late-1")), "the missed set arrived");
    assert_eq!(bob_replica.value(log, "A201"), Some(Value::text("ann-200-0")), "the paste survived the reconnect");
    assert_eq!(bob_replica.value(data, "B2"), Some(Value::Number(38.0)), "the room's undo survived it");

    // Two more sets land while bob is back; each reaches him on the feed, as the app's tick reads
    // one set per poll. A client that skips two sets of a journal that keeps one is caught up by a
    // snapshot instead, and that jump is what bounds a local history (TASK §4's "reasonable
    // limits"): the retained tail is the path that keeps bob's own steps.
    let mut bob_tail_ms = 0.0;
    for row in 2..=3u32 {
        ann_replica
            .submit(&ann, &document, &ann_session, "ann", vec![cell(log, row, 12, &format!("late-{row}"))])
            .expect("ann's set is sequenced");
        let (arrived, bob_tail) = catch_up(&bob, &document, &bob_session, 4 + row as u64, &mut bob_replica);
        assert_eq!(arrived, 1, "the subscription carried the set");
        bob_tail_ms = ms(bob_tail);
    }
    assert_eq!(ann_replica.version(), 8);
    assert_eq!(bob_replica.version(), 8, "bob is at the room's position");
    assert_eq!(bob_replica.value(log, "M4"), Some(Value::text("late-3")), "the last set arrived");

    // --- a late peer joins the compacted room and assembles the same workbook
    let cat = RemoteSession::connect(&server.url(), &token("cat", "bigbook", Role::View, "s-cat"), document.clone()).expect("cat connects");
    let (_cat_session, cat_tail) = join(&cat, &document, "cat", Join::After(Sequence(0)));
    let cat_snapshot = snapshot_frame(&cat_tail).expect("the late join receives the assembled snapshot too");
    assert!(cat_snapshot.len() > PART, "the late snapshot does not fit one frame either");
    let started = Instant::now();
    let mut cat_replica = Replica::blank("cat", Role::View);
    cat_replica.apply_entries(&command_tail(&cat_tail)).expect("the late snapshot and the retained sets apply");
    let late_join_ms = ms(started.elapsed());
    assert_eq!(cat_replica.version(), 8, "the late peer is at the room's position");
    assert_eq!(cat_replica.value(log, "M4"), Some(Value::text("late-3")));
    assert_eq!(cat_replica.value(calc, "I1001"), Some(Value::Number(2000.0)), "the spills arrived in the late snapshot");

    // --- the commit: the merged workbook written as the `.xlsx` the cabinet receives
    let started = Instant::now();
    let commit = bob_replica.commit().expect("the room commits a .xlsx");
    let commit_ms = ms(started.elapsed());
    assert_eq!(commit.version, 8, "the commit is at the room's version");
    assert_eq!(commit.keys, bob_replica.sheet_keys(), "the commit keeps the room's key order");
    assert!(commit.bytes.starts_with(b"PK"), "the commit is a zip container");

    // --- per-user history on the replica: bob's own step reverts, ann's cells stay, and the
    // transport keeps that history on the replica — a hand-made undo set is refused by name and
    // moves no version, so a caller cannot rewrite the room's order.
    let undone = bob_replica.undo_as("bob").expect("bob's own step reverts after the reconnect");
    assert_eq!(undone.version, 9);
    assert_eq!(bob_replica.value(data, "B2"), Some(Value::Number(3.0)), "bob's undo reversed his own undo");
    assert_eq!(bob_replica.value(log, "A201"), Some(Value::text("ann-200-0")), "ann's paste is not bob's to undo");
    assert_eq!(bob_replica.value(log, "M4"), Some(Value::text("late-3")), "the missed sets are not in bob's history");
    Session::acquire(&bob, &document, &bob_session, &Scope::new(CHANGE_SCOPE), 60_000).expect("the change scope is locked");
    let refused = Session::submit(&bob, &document, &bob_session, undone.to_body().expect("the undo encodes"));
    assert!(refused.is_err(), "a caller's undo set is refused");
    if let Err(craft_live::SessionError::Invalid(message)) = &refused {
        assert!(message.contains("undo and redo operations are built by the replica"), "the refusal names the rule: {message}");
    }
    let head = bob.subscribe(&document, &bob_session, Sequence(8)).expect("the subscription reports the head");
    assert!(head.is_empty(), "the refused set took no version");

    // --- the third party: LibreOffice reads the room's commit
    let mut compared = 0usize;
    let mut formulas = 0usize;
    let mut open_ms = 0.0;
    if std::env::var("CRAFT_XLSX_OPEN").as_deref() == Ok("1") {
        let root = std::env::temp_dir().join(format!("gridcraft-room-big-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).expect("the check's directory");
        let file = root.join("room.xlsx");
        fs::write(&file, &commit.bytes).expect("the commit is written");
        let started = Instant::now();
        convert(&root.join("profile-values"), CSV_VALUES, &file, &root.join("values"));
        convert(&root.join("profile-formulas"), CSV_FORMULAS, &file, &root.join("formulas"));
        // The commit read back by GridCraft's own reader is the reference the third party is
        // compared with: the bytes carry the room's formulas and their cached values.
        let check = Replica::from_commit("check", Role::View, commit.clone()).expect("the commit reads back");
        let names: Vec<String> = check.workbook().sheets.iter().map(|sheet| sheet.name.clone()).collect();
        let mut paths: Vec<String> = fs::read_dir(root.join("values"))
            .expect("the value CSVs")
            .map(|entry| entry.expect("an entry").file_name().into_string().expect("a UTF-8 name"))
            .collect();
        paths.sort();
        let mut expected: Vec<String> = names.iter().map(|name| format!("room-{name}.csv")).collect();
        expected.sort();
        assert_eq!(paths, expected, "LibreOffice exported one CSV per sheet, by sheet name");
        let values: Vec<Vec<Vec<String>>> = names.iter().map(|name| read_csv(&root.join("values").join(format!("room-{name}.csv")))).collect();
        let texts: Vec<Vec<Vec<String>>> =
            names.iter().map(|name| read_csv(&root.join("formulas").join(format!("room-{name}.csv")))).collect();
        let anchors = ["Calc!H2", "Calc!J2"];
        let (cells, found) = compare_the_commit(&check, &names, &values, &texts, &anchors);
        compared = cells;
        formulas = found;
        open_ms = ms(started.elapsed());
        assert_eq!(names, ["Data", "Calc", "Log"], "the commit holds the room's sheets in order");
        assert!(compared > 200_000, "every cell of every sheet was compared ({compared})");
        assert!(formulas > 60_000, "the formulas were compared ({formulas})");
        let _ = fs::remove_dir_all(&root);
    } else {
        eprintln!("the third-party phase is skipped; set CRAFT_XLSX_OPEN=1 on a host with LibreOffice");
    }

    eprintln!(
        "ROOM_BIG_WORKBOOK rows={ROWS} sheets=3 operations={operations} seed_bytes={seed_bytes} parts={parts} \
seed_ms={seed_ms:.1} compaction_ms={compaction_ms:.1} join_snapshot_ms={join_ms:.1} \
ann_paste_ms={ann_paste_ms:.1} bob_paste_ms={bob_paste_ms:.1} bob_apply_ms={:.1} ann_apply_ms={:.1} \
undo_ms={undo_ms:.1} ann_undo_ms={:.1} reconnect_ms={reconnect_ms:.1} bob_tail_ms={bob_tail_ms:.1} \
late_join_ms={late_join_ms:.1} commit_bytes={} commit_ms={commit_ms:.1} \
libreoffice_cells={compared} libreoffice_formulas={formulas} libreoffice_ms={open_ms:.1}",
        ms(bob_apply),
        ms(ann_apply),
        ms(ann_undo),
        commit.bytes.len(),
    );
}
