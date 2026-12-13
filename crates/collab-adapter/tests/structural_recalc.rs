//! `Document::apply_ops` under a structural set: the graph patch against the wholesale pass.
//!
//! A structural set (a row inserted or deleted, a sheet added) moves the formulas themselves, so
//! the adapter used to rebuild the dependency graph from every formula and evaluate every formula
//! (§93 left it there). This case measures, for one sheet of `ROWS` × 10 with four formula columns:
//!
//! - `Calc::restructure` on the edited workbook (the graph follows the cells, only what the move
//!   can change is evaluated),
//! - `Calc::recalc_all` on the same edited workbook (what the adapter ran before),
//! - the apply of such a set through a replica (the whole path a room pays: the reference rewrite
//!   every line edit does, the document copy, and the recalculation),
//! - an added sheet, which moves nothing at all.
//!
//! The edited workbook is built here the way the adapter builds it — cells shifted and formulas
//! rewritten with `adjust`, the same call `Document` uses — so both paths see the same document.
//! The sizes double, so a cost that follows the document doubles while a cost that follows the edit
//! stays flat.
//!
//! Env-gated rather than `#[ignore]`d: the measurement runs when the operator sets
//! `CRAFT_BIG_STRUCTURE=1`, and a plain `cargo test` returns at once and says it skipped.

#![allow(clippy::disallowed_methods)] // a native-only measurement: the clock is read off wasm

use std::sync::Arc;
use std::time::{Duration, Instant};

use gridcraft_calc::{Calc, Edit};
use gridcraft_collab_adapter::{Axis, CellInput, Op, Replica, Role, SheetKey};
use gridcraft_core::{CellRef, RangeRef, Value};
use gridcraft_formula::adjust::Edit as Rewrite;
use gridcraft_model::{Cell, Formula, Sheet, Workbook};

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

/// One sheet of `rows` × 10: numbers, text and four formulas per row — the shape TASK §8's
/// `Data` sheet has, and the same sheet §93 measured.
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

/// The workbook a row insert or delete leaves behind, built the way `Document::apply_ops` builds
/// it: the cells move, the features follow, and every formula is rewritten with `adjust`.
fn with_lines(workbook: &Workbook, at: u32, count: u32, insert: bool) -> Workbook {
    let mut wb = workbook.clone();
    let name = wb.sheet(0).expect("Data").name.clone();
    let rewrite = if insert {
        Rewrite::Insert { axis: gridcraft_formula::adjust::Axis::Rows, at, count }
    } else {
        Rewrite::Delete { axis: gridcraft_formula::adjust::Axis::Rows, at, count }
    };
    {
        let sheet = wb.sheet_mut(0).expect("Data");
        if insert {
            sheet.cells.shift_rows(at, i64::from(count));
            sheet.insert_lines(gridcraft_formula::adjust::Axis::Rows, at, count);
        } else {
            sheet.take_cells(RangeRef::rows(at, at.saturating_add(count).saturating_sub(1)));
            sheet.cells.shift_rows(at.saturating_add(count), -i64::from(count));
            sheet.shift_features(gridcraft_formula::adjust::Axis::Rows, at, count, false);
        }
        let formulas: Vec<(CellRef, Arc<Formula>)> = sheet.cells.iter().filter_map(|(c, cell)| cell.formula.clone().map(|f| (c, f))).collect();
        for (c, formula) in formulas {
            let Some(expr) = formula.expr() else { continue };
            let Some(next) = gridcraft_formula::adjust::adjust_if_changed(&expr, &name, &name, &rewrite) else { continue };
            let mut next = Formula::from_expr(next);
            next.array = formula.array;
            next.dynamic = formula.dynamic;
            if let Some(cell) = sheet.cells.get_mut(c) {
                cell.formula = Some(Arc::new(next));
            }
        }
    }
    wb
}

fn ms(duration: Duration) -> f64 {
    duration.as_secs_f64() * 1000.0
}

fn time<R>(f: impl FnOnce() -> R) -> (Duration, R) {
    let started = Instant::now();
    let value = f();
    (started.elapsed(), value)
}

/// One size: the edited workbooks, what the patch and the wholesale pass cost on them, and what the
/// same edits cost through a replica.
struct Profile {
    rows: u32,
    formulas: usize,
    patch_insert: Duration,
    whole_insert: Duration,
    patch_delete: Duration,
    whole_delete: Duration,
    apply_insert: Duration,
    apply_delete: Duration,
    apply_sheet: Duration,
    recalc_all: Duration,
}

fn profile(rows: u32) -> Profile {
    let mut workbook = sheet_workbook(rows);
    Calc::default().recalc_all(&mut workbook);
    let formulas = workbook.sheet(0).map(|s| s.cells.iter().filter(|(_, c)| c.formula.is_some()).count()).unwrap_or(0);
    let middle = rows / 2;

    // The graph a room already holds, warmed on the unedited document.
    let mut calc = Calc::default();
    calc.recalc_all(&mut workbook.clone());

    // The first structural pass after a wholesale recalculation pays fresh pages, and an insert
    // timed after a delete looks cheaper than the same work timed first. Time the second of two
    // runs on the same graph state, so the number is the shift and not the allocator.
    let patch = |insert: bool| {
        let run = || {
            let mut wb = with_lines(&workbook, middle, 1, insert);
            let mut graph = calc.clone();
            let started = Instant::now();
            assert!(graph.restructure(&mut wb, Edit::Lines { sheet: 0, axis: gridcraft_formula::adjust::Axis::Rows, at: middle, count: 1, insert }));
            started.elapsed()
        };
        run();
        run()
    };
    let patch_insert = patch(true);
    let patch_delete = patch(false);
    let whole = |insert: bool| {
        let run = || {
            let mut wb = with_lines(&workbook, middle, 1, insert);
            let started = Instant::now();
            Calc::default().recalc_all(&mut wb);
            started.elapsed()
        };
        run();
        run()
    };
    let whole_insert = whole(true);
    let whole_delete = whole(false);

    // The whole path a room pays. The relay's graph is warmed by one text set first, so the
    // structural set it measures is the patch; a fresh replica would take the wholesale path.
    let mut relay = Replica::new("relay", Role::Edit, workbook.clone());
    let mut peer = Replica::new("peer", Role::Edit, workbook.clone());
    relay.apply_remote(&peer.author(vec![text_cell(CellRef::new(1, 3), "warm")]).expect("a text set")).expect("the relay warms");
    let insert = peer.author(vec![Op::InsertLines { sheet: key(), axis: Axis::Rows, at: middle, count: 1 }]).expect("insert");
    let (apply_insert, _) = time(|| relay.apply_remote(&insert).expect("the relay inserts a row"));
    let delete = peer.author(vec![Op::DeleteLines { sheet: key(), axis: Axis::Rows, at: middle, count: 1 }]).expect("delete");
    let (apply_delete, _) = time(|| relay.apply_remote(&delete).expect("the relay deletes a row"));
    let add = peer.author(vec![Op::AddSheet { key: SheetKey(1), name: "Extra".into() }]).expect("add");
    let (apply_sheet, _) = time(|| relay.apply_remote(&add).expect("the relay adds a sheet"));

    let open = || {
        let mut wb = workbook.clone();
        let started = Instant::now();
        Calc::default().recalc_all(&mut wb);
        started.elapsed()
    };
    open();
    let recalc_all = open();

    Profile { rows, formulas, patch_insert, whole_insert, patch_delete, whole_delete, apply_insert, apply_delete, apply_sheet, recalc_all }
}

#[test]
fn a_structural_set_follows_the_graph_instead_of_rebuilding_it() {
    if std::env::var("CRAFT_BIG_STRUCTURE").as_deref() != Ok("1") {
        eprintln!("skipped the structural measurement; set CRAFT_BIG_STRUCTURE=1 to run it");
        return;
    }
    let mut profiles = Vec::new();
    for rows in [2_500, 5_000, 10_000, 20_000] {
        let p = profile(rows);
        eprintln!(
            "structural_recalc: {:>6} rows, {:>6} formulas: insert patch {:.1} ms vs whole {:.1} ms; \
             delete patch {:.1} ms vs whole {:.1} ms; apply insert {:.1} ms, delete {:.1} ms, \
             add sheet {:.2} ms; a whole recalculation of the document {:.1} ms",
            p.rows,
            p.formulas,
            ms(p.patch_insert),
            ms(p.whole_insert),
            ms(p.patch_delete),
            ms(p.whole_delete),
            ms(p.apply_insert),
            ms(p.apply_delete),
            ms(p.apply_sheet),
            ms(p.recalc_all),
        );
        profiles.push(p);
    }
    // Every size pays less to follow its graph than to rebuild it, and an added sheet — which
    // moves no cell — costs the edit and not the document at all.
    for p in &profiles {
        let patch = ms(p.patch_insert).max(ms(p.patch_delete));
        let whole = ms(p.whole_insert).min(ms(p.whole_delete));
        assert!(patch < whole, "{} rows: the patch costs {patch:.1} ms against the wholesale {whole:.1} ms", p.rows);
        assert!(
            ms(p.apply_sheet) < ms(p.recalc_all) / 4.0,
            "{} rows: adding a sheet costs {:.2} ms against a {:.1} ms recalculation",
            p.rows,
            ms(p.apply_sheet),
            ms(p.recalc_all)
        );
    }
}
