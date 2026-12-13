//! `Document::apply_ops` under a series of text sets: the whole-workbook recalculation §92 named.
//!
//! One replica holds a sheet of `ROWS` × 10 with four formula columns; a peer authors single-cell
//! text sets, one per set, the way a person types. Every applied set used to clone the workbook and
//! run a full `Calc::recalc_all` — rebuild the dependency graph from every formula and evaluate
//! every formula — so one keystroke cost the whole document, and a room's per-set latency grew with
//! the workbook. The case measures, per applied set: the apply itself, a bare `Replica::clone`
//! (the document copy the apply makes for its rollback), and a `recalc_all` on a cloned workbook,
//! so the two shares are visible next to the total.
//!
//! The sizes double, so a cost proportional to the document doubles while a cost proportional to
//! the set stays flat. The series also prints its first and last set: a cost that grows with the
//! number of applied sets would show up there.
//!
//! Env-gated rather than `#[ignore]`d: the measurement runs when the operator sets
//! `CRAFT_BIG_APPLY=1`, and a plain `cargo test` returns at once and says it skipped.

#![allow(clippy::disallowed_methods)] // a native-only measurement: the clock is read off wasm

use std::sync::Arc;
use std::time::{Duration, Instant};

use gridcraft_calc::Calc;
use gridcraft_collab_adapter::{CellInput, Op, Replica, Role, SheetKey};
use gridcraft_core::{CellRef, Value};
use gridcraft_model::{Cell, Formula, Sheet, Workbook};

/// Applied text sets per size, one cell each.
const SETS: u32 = 50;

fn key() -> SheetKey {
    SheetKey(0)
}

fn text_cell(at: CellRef, text: &str) -> Op {
    Op::Cell { sheet: key(), at, input: CellInput::Auto(text.to_owned()) }
}

fn formula(sheet: &mut Sheet, row: u32, col: u32, text: String) {
    let at = CellRef::new(row, col);
    sheet.set_cell(at, Cell { value: Value::Empty, formula: Some(Arc::new(Formula::new(&text))), ..Default::default() });
}

/// One sheet of `rows` × 10: numbers, text and four formulas per row, the shape of TASK §8's
/// `Data` sheet. Column 3 is text no formula reads, which is what the series edits.
fn sheet_workbook(rows: u32) -> Workbook {
    let mut workbook = Workbook::new();
    workbook.sheets[0] = Arc::new(Sheet::new("Data"));
    let sheet = workbook.sheet_mut(0).expect("Data");
    for (col, name) in ["id", "amount", "gross", "label", "delta", "factor", "double", "tag", "weight", "next"].iter().enumerate() {
        sheet.cells.set(CellRef::new(0, col as u32), Cell::value(Value::text(*name)));
    }
    for row in 1..=rows {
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
    workbook
}

fn ms(duration: Duration) -> f64 {
    duration.as_secs_f64() * 1000.0
}

/// The per-set timings of one size: the apply, a bare replica copy, and a full recalculation.
struct Profile {
    rows: u32,
    formulas: usize,
    apply: Vec<Duration>,
    copy: Duration,
    recalc: Duration,
}

fn profile(rows: u32) -> Profile {
    let mut workbook = sheet_workbook(rows);
    Calc::default().recalc_all(&mut workbook);
    let formulas = workbook.sheet(0).map(|s| s.cells.iter().filter(|(_, c)| c.formula.is_some()).count()).unwrap_or(0);
    let mut relay = Replica::new("relay", Role::Edit, workbook.clone());
    let mut peer = Replica::new("peer", Role::Edit, workbook.clone());

    // The copy the apply makes for its rollback, measured on the same document.
    let started = Instant::now();
    let copy = {
        let snapshot = relay.clone();
        drop(snapshot);
        started.elapsed()
    };

    let mut cloned = workbook.clone();
    let started = Instant::now();
    Calc::default().recalc_all(&mut cloned);
    let recalc = started.elapsed();

    let mut apply = Vec::with_capacity(SETS as usize);
    for step in 0..SETS {
        let row = 1 + step % rows.max(1);
        let change = peer.author(vec![text_cell(CellRef::new(row, 3), &format!("typed-{step}"))]).expect("the peer records a text set");
        let started = Instant::now();
        relay.apply_remote(&change).expect("the relay applies the set");
        apply.push(started.elapsed());
    }
    Profile { rows, formulas, apply, copy, recalc }
}

fn mean(values: &[Duration]) -> f64 {
    ms(values.iter().copied().sum::<Duration>()) / values.len() as f64
}

/// The sets after the first: the first one may build the graph and evaluate the workbook, so it
/// is reported apart and never counted in the flat series.
fn warm(apply: &[Duration]) -> &[Duration] {
    apply.get(1..).unwrap_or(&[])
}

#[test]
fn a_series_of_text_sets_costs_the_set_and_not_the_workbook() {
    if std::env::var("CRAFT_BIG_APPLY").as_deref() != Ok("1") {
        eprintln!("skipped the apply measurement; set CRAFT_BIG_APPLY=1 to run it");
        return;
    }
    let mut profiles = Vec::new();
    for rows in [2_500, 5_000, 10_000, 20_000] {
        let p = profile(rows);
        let warm = warm(&p.apply);
        eprintln!(
            "apply_recalc: {:>6} rows, {:>6} formulas: first set {:.1} ms, then mean {:.2} ms per set \
             (min {:.2}, max {:.2}) over {} sets; replica copy {:.2} ms; full recalc {:.1} ms",
            p.rows,
            p.formulas,
            ms(p.apply.first().copied().unwrap_or_default()),
            mean(warm),
            ms(warm.iter().copied().min().unwrap_or_default()),
            ms(warm.iter().copied().max().unwrap_or_default()),
            warm.len(),
            ms(p.copy),
            ms(p.recalc),
        );
        profiles.push(p);
    }
    // The warmed series stays flat: the document grows eightfold from the smallest size to the
    // largest, and a set that cost the workbook would grow with it. The sets of a size also do not
    // grow with their own count: the last is as cheap as the second.
    let smallest = profiles.first().map(|p| mean(warm(&p.apply))).unwrap_or_default();
    for p in &profiles {
        let series = warm(&p.apply);
        let settled = mean(series);
        assert!(
            settled <= smallest * 4.0 + 1.0,
            "{} rows: a warmed set costs {:.2} ms against the smallest workbook's {:.2} ms",
            p.rows,
            settled,
            smallest
        );
        let early = mean(series.get(..10).unwrap_or(series));
        let late = mean(series.get(series.len().saturating_sub(10)..).unwrap_or(series));
        assert!(late <= early * 2.0 + 0.5, "{} rows: the last ten sets cost {:.2} ms against the first ten's {:.2} ms", p.rows, late, early);
    }
}
