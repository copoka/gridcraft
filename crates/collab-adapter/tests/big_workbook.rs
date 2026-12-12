//! The big workbook: TASK §8's "10 000 rows, several sheets" measured headlessly.
//!
//! The room holds three sheets of ten thousand rows — two formula columns on `Data`, three on
//! `Calc`, plain values on `Log`, and two dynamic arrays that spill from `Calc` — and two peers
//! join it: one from the relay's compacted snapshot at the base version, one from the `.xlsx`
//! commit plus the retained tail. Both stay active through content sets, a row insert and delete
//! on `Data`, an added and a deleted sheet, and a structural undo whose image is measured against
//! the transport's 16 MiB frame limit. One peer then builds a 120-step history and undoes 80
//! steps, the other goes away and catches up by its last version, and a third peer joins late
//! from a snapshot and a two-set tail.
//!
//! The snapshot is also split the way the relay splits it: 4 MiB payload parts with a 20-byte
//! part header (`crates/collab-server/src/snapshot.rs`), so every frame stays well under the
//! 16 MiB limit and the assembled bytes decode to the same image. The relay's own split and the
//! socket assembly are covered by `crates/collab-server/tests/it`.
//!
//! Env-gated rather than `#[ignore]`d: the measurement runs when the operator sets
//! `CRAFT_BIG_WORKBOOK=1`, and a plain `cargo test` returns at once and says it skipped.

#![allow(clippy::disallowed_methods)] // a native-only measurement: the clock is read off wasm

use std::sync::Arc;
use std::time::{Duration, Instant};

use gridcraft_calc::Calc;
use gridcraft_collab_adapter::{Axis, CellInput, Op, Replica, Role, SheetKey, Snapshot};
use gridcraft_core::{CellRef, Value};
use gridcraft_model::{Cell, Formula, Sheet, Workbook};

const ROWS: u32 = 10_000;
/// The relay's default snapshot part payload, before its 20-byte `GCSP` header.
const PART: usize = 4 * 1024 * 1024;
const HEADER: usize = 20;
/// The transport's frame limit (`crates/collab-server/src/wire.rs`).
const FRAME_LIMIT: usize = 16 * 1024 * 1024;

fn key(index: u64) -> SheetKey {
    SheetKey(index)
}

fn cell(sheet: SheetKey, a1: &str, input: &str) -> Op {
    Op::Cell { sheet, at: CellRef::parse(a1).expect("a cell address"), input: CellInput::Auto(input.to_string()) }
}

fn formula(sheet: &mut Sheet, row: u32, col: u32, text: String) {
    let at = CellRef::new(row, col);
    sheet.set_cell(at, Cell { value: Value::Empty, formula: Some(Arc::new(Formula::new(&text))), ..Default::default() });
}

/// Three sheets of ten thousand rows: `Data` with numbers, text and three formulas per row,
/// `Calc` with three formulas per row plus two dynamic arrays, `Log` with plain values.
fn big_workbook() -> Workbook {
    let mut workbook = Workbook::new();
    workbook.sheets[0] = Arc::new(Sheet::new("Data"));
    workbook.sheets.push(Arc::new(Sheet::new("Calc")));
    workbook.sheets.push(Arc::new(Sheet::new("Log")));

    {
        let sheet = workbook.sheet_mut(0).expect("Data");
        let headers = ["id", "amount", "gross", "label", "delta", "factor", "double", "tag", "weight", "next"];
        for (col, name) in headers.iter().enumerate() {
            sheet.cells.set(CellRef::new(0, col as u32), Cell::value(Value::text(*name)));
        }
        for row in 1..=ROWS {
            let at = row + 1;
            sheet.cells.set(CellRef::new(row, 0), Cell::value(Value::Number(row as f64)));
            sheet.cells.set(CellRef::new(row, 1), Cell::value(Value::Number((row * 37 % 1000 + 1) as f64)));
            formula(sheet, row, 2, format!("=B{at}*1.1"));
            sheet.cells.set(CellRef::new(row, 3), Cell::value(Value::text(format!("item-{row}"))));
            formula(sheet, row, 4, format!("=C{at}-B{at}"));
            sheet.cells.set(CellRef::new(row, 5), Cell::value(Value::Number((row % 97) as f64)));
            formula(sheet, row, 6, format!("=F{at}*2"));
            sheet.cells.set(CellRef::new(row, 7), Cell::value(Value::text(format!("cat-{}", row % 23))));
            sheet.cells.set(CellRef::new(row, 8), Cell::value(Value::Number(row as f64 * 0.5)));
            formula(sheet, row, 9, format!("=I{at}+1"));
        }
    }
    {
        let sheet = workbook.sheet_mut(1).expect("Calc");
        for row in 1..=ROWS {
            let at = row + 1;
            formula(sheet, row, 0, format!("=Data!A{at}*2"));
            formula(sheet, row, 1, format!("=Data!B{at}+Data!E{at}"));
            sheet.cells.set(CellRef::new(row, 2), Cell::value(Value::Number((row % 13) as f64)));
            sheet.cells.set(CellRef::new(row, 3), Cell::value(Value::text(format!("calc-{row}"))));
            sheet.cells.set(CellRef::new(row, 4), Cell::value(Value::Number((row as f64).sqrt())));
            formula(sheet, row, 5, format!("=E{at}*2"));
        }
        // Two dynamic arrays, away from the used columns: 2 000 spilled cells and a 1 000-cell
        // array read of `Data`.
        formula(sheet, 1, 7, "=SEQUENCE(1000,2)".into());
        formula(sheet, 1, 9, "=Data!B2:B1001".into());
    }
    {
        let sheet = workbook.sheet_mut(2).expect("Log");
        for row in 1..=ROWS {
            for col in 0..10u32 {
                let value =
                    if col % 2 == 0 { Value::Number((row as f64 * (col as f64 + 1.0)) % 997.0) } else { Value::text(format!("log-{row}-{col}")) };
                sheet.cells.set(CellRef::new(row, col), Cell::value(value));
            }
        }
    }
    workbook
}

/// The authored set is applied by its author and delivered to the peer, as the room does. The
/// returned time is what the receiver's apply alone costs.
fn deliver(from: &mut Replica, to: &mut Replica, ops: Vec<Op>) -> Duration {
    let change = from.author(ops).expect("the author commits");
    let started = Instant::now();
    let applied = to.apply_remote(&change).expect("the peer applies");
    let took = started.elapsed();
    assert_eq!(applied.version, change.version);
    took
}

fn assert_same(ann: &Replica, bob: &Replica, cells: &[(u64, &str)]) {
    assert_eq!(ann.sheet_keys(), bob.sheet_keys(), "both peers hold the same sheet keys");
    for &(sheet, at) in cells {
        assert_eq!(ann.value(key(sheet), at), bob.value(key(sheet), at), "{at} on sheet {sheet}");
        assert_eq!(ann.input_text(key(sheet), at), bob.input_text(key(sheet), at), "{at}'s text on sheet {sheet}");
    }
}

/// Peak resident set so far, in KiB. `/proc/self/status` is Linux-specific; elsewhere the case
/// still measures time and reports no RSS.
fn peak_rss_kib() -> u64 {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|status| {
            status.lines().find_map(|line| {
                let rest = line.strip_prefix("VmHWM:")?;
                rest.split_whitespace().next()?.parse().ok()
            })
        })
        .unwrap_or(0)
}

fn mib(kib: u64) -> f64 {
    kib as f64 / 1024.0
}

fn ms(duration: Duration) -> f64 {
    duration.as_secs_f64() * 1000.0
}

/// The wire size of one snapshot part: its payload plus the relay's header, base64'd into the
/// JSON frame the socket carries (the relay's own comment says a 4 MiB part is about 5.3 MiB).
fn wire_part(payload: usize) -> usize {
    (payload + HEADER).div_ceil(3) * 4
}

#[test]
#[allow(clippy::cognitive_complexity)] // one room, one reading order: the phases share the peers
fn a_ten_thousand_row_workbook_joins_edits_undoes_and_reconnects() {
    if std::env::var("CRAFT_BIG_WORKBOOK").as_deref() != Ok("1") {
        eprintln!("skipped the big workbook; set CRAFT_BIG_WORKBOOK=1 to measure it");
        return;
    }
    let baseline = peak_rss_kib();

    // --- the workbook, its recalculation and the room's base replica
    let build_started = Instant::now();
    let mut workbook = big_workbook();
    Calc::default().recalc_all(&mut workbook);
    let build = build_started.elapsed();
    let cells: usize = workbook.sheets.iter().map(|sheet| sheet.cells.iter().count()).sum();
    let formulas: usize = workbook.sheets.iter().map(|sheet| sheet.cells.iter().filter(|(_, cell)| cell.formula.is_some()).count()).sum();
    let spill: usize = workbook.sheets.iter().map(|sheet| sheet.spill.len()).sum();

    let mut relay = Replica::new("relay", Role::Edit, workbook);
    // Two small sets put the room's snapshot at a real version, above the zero a blank replica
    // holds, as a compacted journal does.
    let s1 = relay.author(vec![cell(key(0), "K1", "room")]).expect("v1");
    let s2 = relay.author(vec![cell(key(0), "K2", "=K1&\"-open\"")]).expect("v2");
    let head = relay.version();

    // --- a join from the relay's snapshot, split the way the relay splits it
    let image = relay.document().image();
    let encode_started = Instant::now();
    let bytes = Snapshot::new(image.clone()).encode().expect("the big snapshot encodes");
    let encode = encode_started.elapsed();
    assert!(bytes.len() > FRAME_LIMIT, "the snapshot fits one frame ({} B), so the run does not cross the 16 MiB limit", bytes.len());

    let part = PART.min(bytes.len().max(1));
    let mut assembled = Vec::with_capacity(bytes.len());
    let mut largest_wire = 0;
    for slice in bytes.chunks(part) {
        let wire = wire_part(slice.len());
        assert!(wire < FRAME_LIMIT, "a snapshot part is {wire} B on the wire, over the 16 MiB frame limit");
        largest_wire = largest_wire.max(wire);
        assembled.extend_from_slice(slice);
    }
    let parts = bytes.len().div_ceil(part);
    assert!(parts >= 2, "the snapshot is split into parts");
    assert_eq!(assembled, bytes, "the parts assemble back to the snapshot");
    let restored = Snapshot::decode(&assembled).expect("the assembled snapshot decodes");
    assert_eq!(restored.image.version, image.version, "the assembled snapshot keeps the base version");
    assert_eq!(restored.image.keys, image.keys, "the assembled snapshot keeps the sheet keys");
    assert_eq!(restored.image.workbook.sheets.len(), image.workbook.sheets.len(), "every sheet survives the split");
    for (restored, original) in restored.image.workbook.sheets.iter().zip(&image.workbook.sheets) {
        assert_eq!(restored.name, original.name, "a sheet keeps its name");
        assert_eq!(restored.cells.iter().count(), original.cells.iter().count(), "{} keeps its cells", original.name);
    }

    let join_started = Instant::now();
    let mut ann = Replica::blank("ann", Role::Edit);
    ann.apply_snapshot(restored).expect("ann joins the snapshot");
    let join_snapshot = join_started.elapsed();
    assert_eq!(ann.version(), head, "the snapshot installs at the relay's base version");

    // --- a join from the `.xlsx` commit and the retained tail
    let commit_started = Instant::now();
    let commit = relay.commit().expect("the room commits a .xlsx");
    let commit_time = commit_started.elapsed();
    let commit_bytes = commit.bytes.len();
    let open_started = Instant::now();
    let mut bob = Replica::from_commit("bob", Role::Edit, commit).expect("the commit opens");
    bob.reconnect(&[s1, s2]).expect("the tail applies");
    let join_commit = open_started.elapsed();
    assert_eq!(ann.version(), bob.version());

    // The big content and both dynamic arrays arrived: 2 000 spilled cells from `SEQUENCE`, a
    // 1 000-cell array read of `Data`, and the formulas' cached values.
    assert_same(&ann, &bob, &[(0, "A2"), (0, "J10001"), (1, "A10001"), (1, "H2"), (1, "I2"), (1, "I1001"), (1, "J1001"), (2, "J10001")]);
    assert_eq!(ann.value(key(1), "H2"), Some(Value::Number(1.0)), "the SEQUENCE array spills");
    assert_eq!(ann.value(key(1), "I1001"), Some(Value::Number(2000.0)), "the SEQUENCE array fills its last cell");
    assert_eq!(ann.value(key(1), "J2"), ann.value(key(0), "B2"), "the array read spills Data's column");
    assert_eq!(
        ann.value(key(0), "C10001"),
        ann.value(key(0), "B10001").map(|value| match value {
            Value::Number(n) => Value::Number(n * 1.1),
            other => other,
        }),
        "the last gross formula is cached at join"
    );

    // --- both clients active: a 200-cell block, a row insert and its delete
    let mut applies: Vec<Duration> = Vec::new();
    let patch: Vec<Op> = (0..200u32).map(|row| cell(key(2), &format!("A{}", row + 1), &format!("patch-{row}"))).collect();
    applies.push(deliver(&mut bob, &mut ann, patch));
    assert_eq!(ann.value(key(2), "A200"), Some(Value::text("patch-199")));

    applies.push(deliver(&mut ann, &mut bob, vec![Op::InsertLines { sheet: key(0), axis: Axis::Rows, at: 50, count: 100 }]));
    let shifted = bob.input_text(key(1), "A52").unwrap_or_default();
    assert!(shifted.contains("A152"), "the formula reference followed the inserted rows: {shifted}");
    applies.push(deliver(&mut bob, &mut ann, vec![Op::DeleteLines { sheet: key(0), axis: Axis::Rows, at: 50, count: 100 }]));
    let restored = ann.input_text(key(1), "A52").unwrap_or_default();
    assert!(restored.contains("A52") && !restored.contains("A152"), "the deleted rows brought the reference back: {restored}");

    // --- a sheet added, written by the peer, and deleted while both are active
    let extra = ann.next_sheet_key();
    applies.push(deliver(&mut ann, &mut bob, vec![Op::AddSheet { key: extra, name: "Extra".into() }]));
    assert_eq!(bob.sheet_name(extra), Some("Extra"));
    let writes: Vec<Op> = (0..10u32).map(|row| cell(extra, &format!("B{}", row + 1), &format!("{row}"))).collect();
    applies.push(deliver(&mut bob, &mut ann, writes));
    applies.push(deliver(&mut ann, &mut bob, vec![Op::DeleteSheet { sheet: extra }]));
    assert!(ann.sheet_name(extra).is_none() && bob.sheet_name(extra).is_none(), "the deleted sheet is gone from both");

    // --- a structural undo and the size of the image it has to carry
    applies.push(deliver(&mut ann, &mut bob, vec![Op::InsertLines { sheet: key(1), axis: Axis::Rows, at: 10, count: 50 }]));
    let undo_started = Instant::now();
    let undo = ann.undo().expect("the structural step reverts");
    let undo_bytes = serde_json::to_vec(&undo).expect("the undo encodes").len();
    bob.apply_remote(&undo).expect("the peer applies the structural undo");
    applies.push(undo_started.elapsed());
    assert!(ann.input_text(key(1), "A12").unwrap_or_default().contains("A12"), "the undo brought the Calc row back");

    // --- a long per-user history and its undo
    let history_started = Instant::now();
    for row in 0..120u32 {
        applies.push(deliver(&mut bob, &mut ann, vec![cell(key(2), &format!("L{}", row + 1), &format!("{row}"))]));
    }
    let history = history_started.elapsed();
    let undo_started = Instant::now();
    let mut undone = 0usize;
    while undone < 80 {
        let change = bob.undo().expect("a step of the long history reverts");
        ann.apply_remote(&change).expect("the peer applies the undo");
        undone += 1;
    }
    let undo_time = undo_started.elapsed();
    assert_eq!(bob.value(key(2), "L40"), Some(Value::Number(39.0)), "the earlier history stays");
    assert_eq!(bob.value(key(2), "L41"), Some(Value::Empty), "the undone history is gone");
    assert_eq!(ann.value(key(2), "L120"), Some(Value::Empty), "the peer sees the same undo");

    // --- away and back: the peer catches up by its last version
    let mut missed = Vec::new();
    for row in 0..5u32 {
        missed.push(ann.author(vec![cell(key(2), &format!("M{}", row + 1), &format!("late-{row}"))]).expect("the room moves on"));
    }
    let reconnect_started = Instant::now();
    bob.reconnect(&missed).expect("the tail closes the gap");
    let reconnect = reconnect_started.elapsed();
    assert_eq!(bob.value(key(2), "M5"), Some(Value::text("late-4")), "the missed sets arrived");
    assert!(bob.apply_remote(&missed[0]).expect("a replay is a duplicate").duplicate, "a replay is a duplicate");

    // --- a late join from the compacted snapshot and a short tail
    let late = Snapshot::new(ann.document().image());
    let late_bytes = late.encode().expect("the late snapshot encodes");
    let late_started = Instant::now();
    let mut cat = Replica::blank("cat", Role::Edit);
    cat.apply_snapshot(Snapshot::decode(&late_bytes).expect("the late snapshot decodes")).expect("the late peer joins");
    let late_join = late_started.elapsed();
    let tail = vec![
        ann.author(vec![cell(key(2), "N1", "tail-1")]).expect("a tail set"),
        ann.author(vec![cell(key(2), "N2", "tail-2")]).expect("a tail set"),
    ];
    let catch_started = Instant::now();
    cat.reconnect(&tail).expect("the late peer catches up");
    let catch_up = catch_started.elapsed();
    bob.reconnect(&tail).expect("the active peer receives the same tail");
    assert_same(&cat, &bob, &[(2, "N1"), (2, "N2"), (2, "L40"), (0, "J10001")]);

    let apply_avg = applies.iter().copied().sum::<Duration>() / applies.len().max(1) as u32;
    let apply_max = applies.iter().copied().max().unwrap_or_default();
    let peak = peak_rss_kib();
    eprintln!(
        "BIG_WORKBOOK rows={ROWS} sheets=3 cells={cells} formulas={formulas} spill_cells={spill} \
build_ms={:.1} snapshot_bytes={} snapshot_mib={:.1} snapshot_parts={parts} \
part_payload={} part_wire_max={largest_wire} encode_ms={:.1} join_snapshot_ms={:.1} \
commit_ms={:.1} commit_bytes={commit_bytes} join_commit_ms={:.1} \
apply_count={} apply_ms_avg={:.1} apply_ms_max={:.1} structural_undo_bytes={undo_bytes} \
structural_undo_over_frame={} history_sets=120 history_ms={:.1} undo_steps={undone} undo_ms={:.1} \
undo_ms_per={:.2} reconnect_ms={:.1} late_join_ms={:.1} catch_up_ms={:.1} \
peak_rss_mib={:.1} baseline_rss_mib={:.1}",
        ms(build),
        bytes.len(),
        bytes.len() as f64 / (1024.0 * 1024.0),
        part,
        ms(encode),
        ms(join_snapshot),
        ms(commit_time),
        ms(join_commit),
        applies.len(),
        ms(apply_avg),
        ms(apply_max),
        undo_bytes > FRAME_LIMIT,
        ms(history),
        ms(undo_time),
        ms(undo_time) / undone as f64,
        ms(reconnect),
        ms(late_join),
        ms(catch_up),
        mib(peak),
        mib(baseline),
    );
}
