//! `History::mark_touched` under a peer's mass paste: the cost `adapters.md` §Next 17 names.
//!
//! One replica records a hundred thousand cell states over ten pastes of ten thousand cells; a
//! peer then overwrites the same cells in one set. The check that marks every recorded state the
//! peer wrote used to scan the set per recorded cell, so a hundred-thousand-cell paste against a
//! hundred-thousand-cell history was ten billion comparisons. Each measured apply is run twice on
//! the same document and the same set — once by the replica that recorded the history, once by a
//! clone of the peer that holds the document without history — so the difference is the marks
//! alone, next to the document apply and the whole-workbook recalculation.
//!
//! After the paste the history is fully touched: the author's undo is refused by name, not
//! silently applied. A peer's structural set then clears the history (an image cannot describe
//! moved cells), and the next set pays nothing for marks. A series of small text sets keeps the
//! history and stays in the scanned path.
//!
//! Env-gated rather than `#[ignore]`d: the measurement runs when the operator sets
//! `CRAFT_BIG_HISTORY=1`, and a plain `cargo test` returns at once and says it skipped.

#![allow(clippy::disallowed_methods)] // a native-only measurement: the clock is read off wasm

use std::time::{Duration, Instant};

use gridcraft_collab_adapter::{Axis, CellInput, EditError, Op, Replica, Role, SheetKey};
use gridcraft_core::CellRef;

const ROWS: u32 = 10_000;
const COLS: u32 = 10;
const PASTE: u32 = 1_000;
/// Ten pastes fill the sheet: `PASTE × COLS` cells each, a hundred thousand recorded states.
const PASTES: u32 = 10;

fn key() -> SheetKey {
    SheetKey(0)
}

fn address(row: u32, col: u32) -> CellRef {
    CellRef::new(row, col)
}

/// One paste: `rows × COLS` cells starting at `row0`, numbered so a peer's overwrite differs.
fn paste(row0: u32, rows: u32, tag: &str) -> Vec<Op> {
    let mut ops = Vec::with_capacity((rows * COLS) as usize);
    for row in row0..row0 + rows {
        for col in 0..COLS {
            let input = if col % 2 == 0 { format!("{tag}-{row}") } else { format!("={row}+{col}") };
            ops.push(Op::Cell { sheet: key(), at: address(row, col), input: CellInput::Auto(input) });
        }
    }
    ops
}

/// `ann` records `pastes` pastes, one per set, and `bob` receives each: the version trail a room
/// keeps. Returns the authoring time of the pastes together.
fn record(ann: &mut Replica, bob: &mut Replica, pastes: u32) -> Duration {
    let started = Instant::now();
    for step in 0..pastes {
        let change = ann.author(paste(step * PASTE, PASTE, "ann")).expect("ann records the paste");
        bob.apply_remote(&change).expect("bob receives the paste");
    }
    started.elapsed()
}

fn ms(duration: Duration) -> f64 {
    duration.as_secs_f64() * 1000.0
}

/// One apply of a peer's set measured twice on the same document: `marked` by the replica holding
/// `pastes` recorded steps, `plain` by a clone of the peer, which holds the document without history.
struct Case {
    recorded: Duration,
    marked: Duration,
    plain: Duration,
    ann: Replica,
    bob: Replica,
}

fn case(pastes: u32, rows: u32) -> Case {
    let mut ann = Replica::blank("ann", Role::Edit);
    let mut bob = Replica::blank("bob", Role::Edit);
    let recorded = record(&mut ann, &mut bob, pastes);
    let mut plain = bob.clone();
    let change = bob.author(paste(0, rows, "bob")).expect("bob records the set");
    let started = Instant::now();
    ann.apply_remote(&change).expect("ann applies the set");
    let marked = started.elapsed();
    let started = Instant::now();
    plain.apply_remote(&change).expect("the same document without history applies it");
    let plain_time = started.elapsed();
    assert_eq!(ann.version(), plain.version(), "both replicas applied the same set");
    Case { recorded, marked, plain: plain_time, ann, bob }
}

#[test]
fn a_peer_mass_paste_marks_a_hundred_thousand_recorded_cells_in_linear_time() {
    if std::env::var("CRAFT_BIG_HISTORY").as_deref() != Ok("1") {
        eprintln!("skipped the history measurement; set CRAFT_BIG_HISTORY=1 to run it");
        return;
    }
    let sheet_cells = ROWS * COLS;
    let row = |label: &str, c: &Case| {
        eprintln!(
            "history_touch: {label}: document apply {:.1} ms, with the marks {:.1} ms, marks {:.1} ms \
             (record {:.0} ms)",
            ms(c.plain),
            ms(c.marked),
            ms(c.marked.saturating_sub(c.plain)),
            ms(c.recorded),
        );
    };

    let small_none = case(0, PASTE);
    let small_ten = case(1, PASTE);
    let small_all = case(PASTES, PASTE);
    let big_none = case(0, ROWS);
    let big_all = case(PASTES, ROWS);
    eprintln!("history_touch: {sheet_cells} cells on one sheet, {} cells per paste", PASTE * COLS);
    row("10 000-cell peer set, no history", &small_none);
    row("10 000-cell peer set, 10 000 recorded cells", &small_ten);
    row("10 000-cell peer set, 100 000 recorded cells", &small_all);
    row("100 000-cell peer paste, no history", &big_none);
    row("100 000-cell peer paste, 100 000 recorded cells", &big_all);

    // The marks are a table build and one lookup per recorded cell next to a document apply that
    // writes and recalculates a hundred thousand cells: 15–27 ms against a 130–170 ms apply here.
    // Before the index the 10 000-cell set against a 100 000-cell history measured 515 ms of marks
    // and the 100 000-cell paste 3 051 ms (STATUS §92), so a quarter-second of slack keeps the
    // check meaningful without turning it into a timing race on a busy host.
    let slack = Duration::from_millis(250);
    for (label, case) in [("the 100 000-cell paste", &big_all), ("the 10 000-cell set", &small_all)] {
        assert!(
            case.marked < case.plain + slack,
            "{label} against 100 000 recorded cells stays near the document apply: {:.1} ms vs {:.1} ms",
            ms(case.marked),
            ms(case.plain)
        );
    }

    // Every recorded state was written by the peer, so the author's undo is refused by name.
    let (mut ann, mut bob) = (big_all.ann.clone(), big_all.bob.clone());
    assert_eq!(ann.undo(), Err(EditError::CellChanged { sheet: key(), at: address((PASTES - 1) * PASTE, 0) }));

    // --- a series of small text sets on the touched history, then a structural set
    let series_started = Instant::now();
    for step in 0..50u32 {
        let ops = paste(step % (ROWS - 10), 1, "bob-series");
        let change = bob.author(ops).expect("bob records the set");
        ann.apply_remote(&change).expect("ann applies the set");
    }
    let series = series_started.elapsed();

    let cleared_started = Instant::now();
    let change = bob.author(vec![Op::InsertLines { sheet: key(), axis: Axis::Rows, at: 0, count: 1 }]).expect("bob inserts a line");
    ann.apply_remote(&change).expect("ann applies the structural set");
    assert_eq!(ann.undo(), Err(EditError::NothingToUndo), "a remote structural set starts the history over");
    let cleared = cleared_started.elapsed();
    let change = bob.author(paste(1, PASTE, "bob-after")).expect("bob records a set");
    let started = Instant::now();
    ann.apply_remote(&change).expect("ann applies the set");
    let after_clear = started.elapsed();

    eprintln!(
        "history_touch: 50 small sets on the touched history {:.1} ms (mean {:.1} ms, mostly the whole-workbook \
         recalculation); structural set and its clear {:.1} ms; the next 10 000-cell set with no history {:.1} ms",
        ms(series),
        ms(series) / 50.0,
        ms(cleared),
        ms(after_clear)
    );
}
