//! The app's own line commands narrow the reference rewrite the way the room does.
//!
//! `home.insertRows`/`home.deleteRows` used to run `Workbook::rewrite_refs`, which parses and
//! adjusts every formula in the workbook; they now take the graph's answer
//! (`Calc::line_rewrite_plan`) and adjust only the formulas the line can change, the path the
//! collaboration adapter took in increments 47–48. The structural recalculation that follows rides
//! the same graph (`Calc::restructure`, §94–§95) instead of being rebuilt from every formula, and
//! falls back to `recalc_all` for what the patch does not cover. This case holds all of it:
//!
//! - **conformance**: a command and the same edit through the wholesale walk plus a whole
//!   recalculation leave the same document, cell for cell (a formula reading one cell, a range
//!   spanning the line, `#REF!`, an `INDIRECT`, a cross-sheet reader and a dynamic array, on rows
//!   and columns, one area and several), and the `.xlsx` commit carries those same references;
//!   the rewrite reads only the formulas it names (`rewrite_formulas_read`);
//! - **the recalculation path**: a sheet with no spill follows the graph and evaluates only what
//!   the line can change, a sheet whose dynamic array the line would move runs the wholesale pass,
//!   and both leave the document the wholesale walk does; a multi-area delete and a column move
//!   ride the same patch (§101) against the wholesale path and the commit;
//! - **measurement** (`CRAFT_BIG_APP=1`): the command end to end, its rewrite phase against the
//!   wholesale walk, the whole recalculation it no longer pays, and the formulas each reads, on
//!   10 000–80 000 formulas.

#![allow(clippy::disallowed_methods)] // a native-only measurement: the clock is read off wasm

use std::sync::Arc;
use std::time::{Duration, Instant};

use gridcraft_calc::Calc;
use gridcraft_core::{CellRef, Value};
use gridcraft_engine::{DocState, Session, Trust};
use gridcraft_formula::adjust::{Axis, Edit as Rewrite};
use gridcraft_model::{Cell, Formula, Sheet, Workbook};

fn session(workbook: &Workbook) -> Session {
    let mut s = Session::new();
    s.add_document(DocState::new(workbook.clone(), None, "book".into(), Trust::Local));
    s
}

/// Every cell of every sheet as (sheet, cell, formula text, cached value and array range): what two
/// documents must agree on after the same edit.
fn cells(wb: &Workbook) -> Vec<(String, String, String, String)> {
    let mut out = Vec::new();
    for sheet in &wb.sheets {
        for (at, cell) in sheet.cells.iter() {
            let formula = cell.formula.as_ref();
            let text = formula.map(|f| f.text.to_string()).unwrap_or_default();
            let array = formula.and_then(|f| f.array).map(|array| array.a1()).unwrap_or_default();
            out.push((sheet.name.clone(), at.a1(), text, format!("{:?}|{array}", cell.value)));
        }
    }
    out
}

fn formula(sheet: &mut Sheet, at: &str, text: &str) {
    let at = CellRef::parse(at).expect("a cell");
    sheet.set_cell(at, Cell { value: Value::Empty, formula: Some(Arc::new(Formula::new(text))), ..Default::default() });
}

/// Two sheets, twelve rows of numbers, and formulas on both sides of any line this case moves: one
/// cell, a range that spans it, `#REF!` once its cell is deleted, an `INDIRECT`, a cross-sheet
/// reader and a dynamic array.
fn workbook() -> Workbook {
    let mut wb = Workbook::new();
    wb.sheets[0] = Arc::new(Sheet::new("Data"));
    wb.sheets.push(Arc::new(Sheet::new("Report")));
    let sheet = wb.sheet_mut(0).expect("Data");
    for row in 1..=12u32 {
        sheet.cells.set(CellRef::new(row - 1, 0), Cell::value(Value::Number(f64::from(row))));
        sheet.cells.set(CellRef::new(row - 1, 2), Cell::value(Value::text(format!("row-{row}"))));
    }
    formula(sheet, "B1", "=SUM(A1:A12)");
    formula(sheet, "B2", "=A3");
    formula(sheet, "B3", "=A10");
    formula(sheet, "B4", "=INDIRECT(\"A11\")");
    formula(sheet, "B5", "=Report!A2");
    formula(sheet, "D1", "=A10:A12");
    let sheet = wb.sheet_mut(1).expect("Report");
    formula(sheet, "A1", "=Data!A3");
    formula(sheet, "A2", "=SUM(Data!A1:A12)");
    wb
}

/// The same edit through the wholesale walk and a whole recalculation: the path the command took
/// before it narrowed, and the second voice this case compares with.
fn wholesale(wb: &Workbook, sheet: usize, axis: Axis, areas: &[(u32, u32)], insert: bool) -> Workbook {
    let mut wb = wb.clone();
    let name = wb.sheet(sheet).expect("a sheet").name.clone();
    let edits: Vec<Rewrite> =
        areas.iter().map(|&(at, count)| if insert { Rewrite::Insert { axis, at, count } } else { Rewrite::Delete { axis, at, count } }).collect();
    {
        let sh = wb.sheet_mut(sheet).expect("a sheet");
        if insert {
            let (at, count) = areas[0];
            match axis {
                Axis::Rows => sh.cells.shift_rows(at, i64::from(count)),
                Axis::Cols => sh.cells.shift_cols(at, i64::from(count)),
            }
            sh.insert_lines(axis, at, count);
        } else {
            // Cells move once, then the features of each area from the last one back.
            let ascending: Vec<(u32, u32)> = areas.iter().rev().copied().collect();
            match axis {
                Axis::Rows => sh.cells.delete_rows(&ascending),
                Axis::Cols => sh.cells.delete_cols(&ascending),
            }
            for &(at, count) in areas {
                sh.shift_features(axis, at, count, false);
            }
        }
    }
    wb.rewrite_refs_many(&name, &edits).expect("the wholesale rewrite");
    Calc::new().recalc_all(&mut wb);
    wb
}

/// `sheet.moveColumns` through the wholesale walk and a whole recalculation: the steps the command
/// takes (make room at `before`, move the block, close the hole) without the graph's patch.
fn wholesale_move_columns(wb: &Workbook, from: u32, count: u32, before: u32) -> Workbook {
    use gridcraft_formula::adjust::Edit as Ref;
    let mut wb = wb.clone();
    let name = wb.sheet(0).expect("a sheet").name.clone();
    let moved_from = if before <= from { from + count } else { from };
    let source = gridcraft_core::RangeRef::cols(moved_from, moved_from + count - 1);
    wb.sheet_mut(0).expect("a sheet").cells.shift_cols(before, i64::from(count));
    let cells = wb.sheet_mut(0).expect("a sheet").take_cells(source);
    {
        let sheet = wb.sheet_mut(0).expect("a sheet");
        for (cell, value) in cells {
            sheet.cells.set(CellRef::new(cell.row, before + (cell.col - moved_from)), value);
        }
    }
    wb.sheet_mut(0).expect("a sheet").cells.shift_cols(moved_from + count, -i64::from(count));
    let edits = [
        Ref::Insert { axis: Axis::Cols, at: before, count },
        Ref::Move { from: source, to_row: 0, to_col: before },
        Ref::Delete { axis: Axis::Cols, at: moved_from, count },
    ];
    wb.rewrite_refs_many(&name, &edits).expect("the wholesale rewrite");
    Calc::new().recalc_all(&mut wb);
    wb
}

/// One line command through a session, and how many cell formulas its rewrite read.
fn app(wb: &Workbook, command: &str, lines: &str) -> (Workbook, usize) {
    let mut s = session(wb);
    let key = if command.ends_with("Columns") { "cols" } else { "rows" };
    gridcraft_model::reset_rewrite_formulas_read();
    s.execute(command, serde_json::json!({ key: lines })).expect("the line command");
    let read = gridcraft_model::rewrite_formulas_read();
    let wb = (*s.doc().expect("a document").wb).clone();
    (wb, read)
}

/// One line command through a session, and how many formulas its recalculation evaluated.
fn app_recalc(wb: &Workbook, command: &str, lines: &str) -> (Workbook, usize) {
    let mut s = session(wb);
    let key = if command.ends_with("Columns") { "cols" } else { "rows" };
    s.execute(command, serde_json::json!({ key: lines })).expect("the line command");
    let d = s.doc().expect("a document");
    ((*d.wb).clone(), d.calc.last_recalc_cells)
}

/// [`app_recalc`] for a command with its own arguments, and how many cell formulas its rewrite
/// read.
fn app_recalc_args_read(wb: &Workbook, command: &str, args: serde_json::Value) -> (Workbook, usize, usize) {
    let mut s = session(wb);
    gridcraft_model::reset_rewrite_formulas_read();
    gridcraft_model::reset_rewrite_formulas_in_place();
    gridcraft_model::reset_used_range_counters();
    s.execute(command, args).expect("the command");
    let read = gridcraft_model::rewrite_formulas_read();
    assert_eq!(gridcraft_model::rewrite_formulas_in_place(), read, "{command}: the structural rewrite adjusts every formula it reads in place");
    let d = s.doc().expect("a document");
    ((*d.wb).clone(), d.calc.last_recalc_cells, read)
}

/// A cell's formula text in a document, or an empty string.
fn text(wb: &Workbook, sheet: usize, at: &str) -> String {
    let at = CellRef::parse(at).expect("a cell");
    wb.sheet(sheet).and_then(|sh| sh.cell(at)).and_then(|cell| cell.formula.as_ref()).map(|f| f.text.to_string()).unwrap_or_default()
}

/// The formulas a workbook holds, on every sheet.
fn formulas(wb: &Workbook) -> usize {
    wb.sheets.iter().map(|sheet| sheet.cells.iter().filter(|(_, cell)| cell.formula.is_some()).count()).sum()
}

/// One line edit as a case names it: the command that runs it, the lines it names, and the same
/// edit as the wholesale path and the graph take it.
struct Case {
    name: &'static str,
    command: &'static str,
    lines: &'static str,
    axis: Axis,
    areas: Vec<(u32, u32)>,
    insert: bool,
}

/// One edit: the command, the wholesale path, the commit and the narrowing.
fn case(wb: &Workbook, sheet: usize, edit: &Case) {
    let (narrowed, read) = app(wb, edit.command, edit.lines);
    let whole = wholesale(wb, sheet, edit.axis, &edit.areas, edit.insert);
    let name = edit.name;
    assert_eq!(cells(&narrowed), cells(&whole), "{name}: the app's narrowed rewrite leaves the document the wholesale walk does");
    // The commit is a third opinion: the file carries the same references the document does.
    let bytes = gridcraft_xlsx::write_xlsx(&narrowed).expect("the file");
    let (back, warnings) = gridcraft_xlsx::read_xlsx(&bytes).expect("the file reads back");
    assert!(warnings.warnings.is_empty(), "{name}: the file writes back without warnings: {warnings:?}");
    assert_eq!(cells(&back), cells(&narrowed), "{name}: the commit carries the same cells");
    // The rewrite read only the formulas the graph named, not the whole workbook.
    assert!(read < formulas(wb), "{name}: the rewrite read {read} of {} formulas", formulas(wb));
}

#[test]
fn a_line_command_rewrites_only_what_the_line_reaches() {
    let wb = workbook();
    let rows = Axis::Rows;
    let cases = [
        Case { name: "insert two rows mid-line", command: "home.insertRows", lines: "5:6", axis: rows, areas: vec![(4, 2)], insert: true },
        Case { name: "insert a row on the first line", command: "home.insertRows", lines: "1:1", axis: rows, areas: vec![(0, 1)], insert: true },
        Case { name: "delete a row through a range", command: "home.deleteRows", lines: "6:6", axis: rows, areas: vec![(5, 1)], insert: false },
        Case { name: "delete several areas", command: "home.deleteRows", lines: "3:3,7:8", axis: rows, areas: vec![(6, 2), (2, 1)], insert: false },
        Case { name: "insert a column", command: "home.insertColumns", lines: "C:C", axis: Axis::Cols, areas: vec![(2, 1)], insert: true },
        Case { name: "delete a column", command: "home.deleteColumns", lines: "C:C", axis: Axis::Cols, areas: vec![(2, 1)], insert: false },
    ];
    for edit in &cases {
        case(&wb, 0, edit);
    }
    // Deleting the line `=A10` reads leaves `#REF!`, on the same path.
    let deleted = app(&wb, "home.deleteRows", "10:10").0;
    assert_eq!(text(&deleted, 0, "B3"), "#REF!");
    assert_eq!(text(&wholesale(&wb, 0, rows, &[(9, 1)], false), 0, "B3"), "#REF!");
}

/// A line below every formula plans nothing: the rewrite reads no cell formula but the dynamic one,
/// and the document is still the wholesale walk's.
#[test]
fn a_line_below_the_data_reads_no_cell_formula() {
    let wb = workbook();
    let (narrowed, read) = app(&wb, "home.insertRows", "14:14");
    let whole = wholesale(&wb, 0, Axis::Rows, &[(13, 1)], true);
    assert_eq!(cells(&narrowed), cells(&whole));
    assert_eq!(read, 1, "only the dynamic formula, whose references are known while evaluating");
}

/// A formula that reads its own cell (`ROW()+COLUMN()`) holds no precedent area: a line edit that
/// moves it must recalculate it, as the wholesale path does.
#[test]
fn a_moved_position_formula_recalculates_on_a_line_edit() {
    let mut ws = plain();
    if let Some(sheet) = ws.sheet_mut(0) {
        formula(sheet, "F20", "=ROW()+COLUMN()");
    }
    let (moved, evaluated) = app_recalc(&ws, "home.deleteRows", "7:8");
    let whole = wholesale(&ws, 0, Axis::Rows, &[(6, 2)], false);
    assert_eq!(cells(&moved), cells(&whole), "the moved position formula recalculates as the wholesale path does");
    let value = moved.sheet(0).and_then(|s| s.cell(CellRef::parse("F18").expect("a cell"))).map(|c| c.value.clone());
    assert_eq!(value, Some(Value::Number(24.0)), "F18: ROW() 18 + COLUMN() 6");
    assert!(evaluated < formulas(&ws), "only the formulas the line reaches are evaluated ({evaluated} of {})", formulas(&ws));
}

/// [`workbook`] without its dynamic array: no spill area is laid out, so the recalculation that
/// follows a line edit can follow the graph instead of running the wholesale pass.
fn plain() -> Workbook {
    let mut wb = workbook();
    if let Some(sheet) = wb.sheet_mut(0) {
        sheet.remove_cell(CellRef::parse("D1").expect("a cell"));
    }
    wb
}

/// The recalculation after a line edit follows the graph where it can: the spill-free sheet
/// evaluates only what the line can change and lands on the wholesale walk's document; the sheet
/// holding a dynamic array — whose spill area is laid out from its anchor's result and does not
/// move with the anchor — runs the whole recalculation, and lands there too.
#[test]
fn the_structural_recalculation_follows_the_graph() {
    let ws = plain();
    let total = formulas(&ws);
    let rows = Axis::Rows;
    let cases = [
        Case { name: "insert two rows mid-line", command: "home.insertRows", lines: "5:6", axis: rows, areas: vec![(4, 2)], insert: true },
        Case { name: "insert a row on the first line", command: "home.insertRows", lines: "1:1", axis: rows, areas: vec![(0, 1)], insert: true },
        Case { name: "delete a row through a range", command: "home.deleteRows", lines: "6:6", axis: rows, areas: vec![(5, 1)], insert: false },
        Case { name: "delete the line a formula reads", command: "home.deleteRows", lines: "10:10", axis: rows, areas: vec![(9, 1)], insert: false },
        Case { name: "insert a column", command: "home.insertColumns", lines: "C:C", axis: Axis::Cols, areas: vec![(2, 1)], insert: true },
        Case { name: "delete a column", command: "home.deleteColumns", lines: "C:C", axis: Axis::Cols, areas: vec![(2, 1)], insert: false },
    ];
    for edit in &cases {
        let name = edit.name;
        let (narrowed, evaluated) = app_recalc(&ws, edit.command, edit.lines);
        let whole = wholesale(&ws, 0, edit.axis, &edit.areas, edit.insert);
        assert_eq!(cells(&narrowed), cells(&whole), "{name}: the graph-following recalculation leaves the wholesale document");
        assert!(evaluated < total, "{name}: the recalculation evaluated {evaluated} of {total} formulas");
    }
    // A spill area does not move with its anchor, so the patch refuses the edit and the whole
    // recalculation runs — the document is still the wholesale walk's.
    let spilled = workbook();
    let total = formulas(&spilled);
    let (narrowed, evaluated) = app_recalc(&spilled, "home.deleteRows", "6:6");
    assert_eq!(cells(&narrowed), cells(&wholesale(&spilled, 0, rows, &[(5, 1)], false)), "the fallback leaves the wholesale document");
    assert!(evaluated >= total, "the fallback evaluates every formula ({evaluated} of {total} at least)");
}

/// A multi-area delete and a column move follow the graph: the document is the wholesale path's
/// cell for cell, the `.xlsx` commit carries it, and the recalculation evaluated fewer formulas
/// than the sheet holds.
#[test]
fn a_multi_area_delete_and_a_column_move_follow_the_graph() {
    let ws = plain();
    let total = formulas(&ws);
    let rows = Axis::Rows;
    // Two areas deleted in one command, the last area first as the command applies them.
    gridcraft_model::reset_rows_moved();
    let (deleted, evaluated) = app_recalc(&ws, "home.deleteRows", "3:3,7:8");
    assert!(gridcraft_model::rows_taken_cells() > 0, "the delete takes whole rows through `take_rows`");
    assert!(gridcraft_model::rows_put_cells() > 0, "and stores them back through `put_rows`");
    let whole = wholesale(&ws, 0, rows, &[(6, 2), (2, 1)], false);
    assert_eq!(cells(&deleted), cells(&whole), "the multi-area delete leaves the wholesale path's document");
    assert!(evaluated < total, "the multi-area delete evaluated {evaluated} of {total} formulas");
    let bytes = gridcraft_xlsx::write_xlsx(&deleted).expect("the file");
    let (back, warnings) = gridcraft_xlsx::read_xlsx(&bytes).expect("the file reads back");
    assert!(warnings.warnings.is_empty(), "the file writes back without warnings: {warnings:?}");
    assert_eq!(cells(&back), cells(&deleted), "the commit carries the same cells");

    // A block of columns laid down before another: the block's permutation, not a whole pass, and
    // one rewrite pass over the formulas it reaches (the command used to walk every formula once
    // per step of the move).
    let (moved, evaluated, read) = app_recalc_args_read(&ws, "sheet.moveColumns", serde_json::json!({"cols": "B:C", "before": 4}));
    let whole = wholesale_move_columns(&ws, 1, 2, 4);
    assert_eq!(cells(&moved), cells(&whole), "the column move leaves the wholesale path's document");
    assert!(evaluated < total, "the column move evaluated {evaluated} of {total} formulas");
    assert!(read < total, "the column move's rewrite read {read} of {total} formulas once, not three passes");
    let bytes = gridcraft_xlsx::write_xlsx(&moved).expect("the file");
    let (back, warnings) = gridcraft_xlsx::read_xlsx(&bytes).expect("the file reads back");
    assert!(warnings.warnings.is_empty(), "the file writes back without warnings: {warnings:?}");
    assert_eq!(cells(&back), cells(&moved), "the commit carries the same cells");
}

/// [`Instant`] as milliseconds, for the measurement's report.
fn ms(duration: Duration) -> f64 {
    duration.as_secs_f64() * 1000.0
}

/// One sheet of `rows` × 10 with four formulas a row: the shape TASK §8's `Data` sheet has and the
/// one the room's measurements use.
fn big(rows: u32) -> Workbook {
    let mut wb = Workbook::new();
    wb.sheets[0] = Arc::new(Sheet::new("Data"));
    let sheet = wb.sheet_mut(0).expect("Data");
    for (col, name) in ["id", "amount", "gross", "label", "delta", "factor", "double", "tag", "weight", "next"].iter().enumerate() {
        sheet.cells.set(CellRef::new(0, col as u32), Cell::value(Value::text(*name)));
    }
    for row in 1..=rows {
        let at = row + 1;
        sheet.cells.set(CellRef::new(row, 0), Cell::value(Value::Number(row as f64)));
        sheet.cells.set(CellRef::new(row, 1), Cell::value(Value::Number((row * 37 % 1000 + 1) as f64)));
        formula(sheet, &format!("C{at}"), &format!("=B{at}*1.1"));
        sheet.cells.set(CellRef::new(row, 3), Cell::value(Value::text(format!("item-{row}"))));
        formula(sheet, &format!("E{at}"), &format!("=C{at}-B{at}"));
        sheet.cells.set(CellRef::new(row, 5), Cell::value(Value::Number((row % 97) as f64)));
        formula(sheet, &format!("G{at}"), &format!("=F{at}*2"));
        sheet.cells.set(CellRef::new(row, 7), Cell::value(Value::text(format!("cat-{}", row % 23))));
        sheet.cells.set(CellRef::new(row, 8), Cell::value(Value::Number(row as f64 * 0.5)));
        formula(sheet, &format!("J{at}"), &format!("=I{at}+1"));
    }
    wb
}

/// What one size pays: the command end to end, the same edit through the wholesale walk and a whole
/// recalculation (the path the command took before it followed the graph), the recalculation alone,
/// its rewrite phase narrowed and wholesale, and the formulas each of them reads.
struct Profile {
    rows: u32,
    formulas: usize,
    command: Duration,
    wholesale_command: Duration,
    whole_recalc: Duration,
    rewrite_narrowed: Duration,
    rewrite_wholesale: Duration,
    rewrite_below: Duration,
    read_narrowed: usize,
    read_wholesale: usize,
    read_below: usize,
}

fn profile(rows: u32) -> Profile {
    let workbook = big(rows);
    let middle = rows / 2;
    let total = formulas(&workbook);
    let edit = Rewrite::Insert { axis: Axis::Rows, at: middle, count: 1 };

    // The command end to end: the shift, the features, the rewrite and the recalculation that
    // follows the graph. Timed twice on fresh sessions and the second reported, so the number is
    // the work and not the first-touch pages.
    let run = || {
        let mut s = session(&workbook);
        let started = Instant::now();
        s.execute("home.insertRows", serde_json::json!({"rows": format!("{}:{}", middle + 1, middle + 1)})).expect("the command");
        started.elapsed()
    };
    run();
    let command = run();

    // The same edit through the wholesale walk and a whole recalculation: what the command paid
    // before the recalculation followed the graph.
    let before = || {
        let started = Instant::now();
        wholesale(&workbook, 0, Axis::Rows, &[(middle, 1)], true);
        started.elapsed()
    };
    before();
    let wholesale_command = before();

    // The whole recalculation alone, on the shifted workbook: the term the command no longer pays.
    let recalculation = || {
        let mut wb = {
            let mut wb = workbook.clone();
            if let Some(sheet) = wb.sheet_mut(0) {
                sheet.cells.shift_rows(middle, 1);
                sheet.insert_lines(Axis::Rows, middle, 1);
            }
            wb
        };
        let started = Instant::now();
        Calc::new().recalc_all(&mut wb);
        started.elapsed()
    };
    recalculation();
    let whole_recalc = recalculation();

    // The rewrite phase alone, on the same shifted workbook: what the command reads now, against
    // the walk over every formula it used to run.
    let shifted = || {
        let mut wb = workbook.clone();
        if let Some(sheet) = wb.sheet_mut(0) {
            sheet.cells.shift_rows(middle, 1);
            sheet.insert_lines(Axis::Rows, middle, 1);
        }
        wb
    };
    let narrowed = || {
        let mut calc = Calc::new();
        calc.recalc_all(&mut workbook.clone());
        let mut wb = shifted();
        gridcraft_model::reset_rewrite_formulas_read();
        let started = Instant::now();
        let plan = calc.line_rewrite_plan(&workbook, 0, Axis::Rows, &[gridcraft_calc::LineEdit { at: middle, count: 1, insert: true }]);
        wb.rewrite_refs_many_visiting("Data", std::slice::from_ref(&edit), &plan).expect("the planned rewrite");
        (started.elapsed(), gridcraft_model::rewrite_formulas_read())
    };
    let whole = || {
        let mut wb = shifted();
        gridcraft_model::reset_rewrite_formulas_read();
        let started = Instant::now();
        wb.rewrite_refs_many("Data", std::slice::from_ref(&edit)).expect("the whole rewrite");
        (started.elapsed(), gridcraft_model::rewrite_formulas_read())
    };
    narrowed();
    let (rewrite_narrowed, read_narrowed) = narrowed();
    whole();
    let (rewrite_wholesale, read_wholesale) = whole();

    // A line below the data reaches no formula: the plan is empty and the rewrite reads nothing.
    let mut calc = Calc::new();
    calc.recalc_all(&mut workbook.clone());
    let below = |calc: &Calc| {
        let mut wb = workbook.clone();
        if let Some(sheet) = wb.sheet_mut(0) {
            sheet.cells.shift_rows(rows + 1, 1);
            sheet.insert_lines(Axis::Rows, rows + 1, 1);
        }
        let line = Rewrite::Insert { axis: Axis::Rows, at: rows + 1, count: 1 };
        gridcraft_model::reset_rewrite_formulas_read();
        let started = Instant::now();
        let plan = calc.line_rewrite_plan(&workbook, 0, Axis::Rows, &[gridcraft_calc::LineEdit { at: rows + 1, count: 1, insert: true }]);
        wb.rewrite_refs_many_visiting("Data", std::slice::from_ref(&line), &plan).expect("the planned rewrite");
        (started.elapsed(), gridcraft_model::rewrite_formulas_read())
    };
    below(&calc);
    let (rewrite_below, read_below) = below(&calc);

    Profile {
        rows,
        formulas: total,
        command,
        wholesale_command,
        whole_recalc,
        rewrite_narrowed,
        rewrite_wholesale,
        rewrite_below,
        read_narrowed,
        read_wholesale,
        read_below,
    }
}

/// The two structural commands the patch now follows, as the measurement runs them.
#[derive(Clone, Copy)]
enum Structural {
    /// Two rows deleted in one command, the areas apart.
    Areas,
    /// A block of two columns laid down before another.
    MoveColumns,
}

impl Structural {
    fn name(self) -> &'static str {
        match self {
            Structural::Areas => "a multi-area delete",
            Structural::MoveColumns => "a column move",
        }
    }
}

/// What one structural command pays: the command end to end, the same edit through the wholesale
/// walk and a whole recalculation, the whole recalculation alone (the term the command no longer
/// pays), the formulas the command's recalculation evaluated, and — for a column move — the
/// phases left in the command's edit: the sheet's used-range check before the plan, the graph's
/// plan, the cell window and the narrowed rewrite.
struct Paid {
    command: Duration,
    wholesale: Duration,
    recalc: Duration,
    evaluated: usize,
    read: usize,
    edge: Duration,
    plan: Duration,
    rewrite: Duration,
    cells: Duration,
    resolve: Duration,
}

fn paid(workbook: &Workbook, rows: u32, kind: Structural) -> Paid {
    let middle = rows / 2;
    let run = || {
        let mut s = session(workbook);
        let args = match kind {
            Structural::Areas => serde_json::json!({"rows": format!("{}:{},{}:{}", middle + 1, middle + 1, rows - 1, rows - 1)}),
            Structural::MoveColumns => serde_json::json!({"cols": "B:C", "before": 8}),
        };
        let command = match kind {
            Structural::Areas => "home.deleteRows",
            Structural::MoveColumns => "sheet.moveColumns",
        };
        gridcraft_model::reset_rewrite_formulas_read();
        gridcraft_model::reset_rewrite_formulas_in_place();
        gridcraft_model::reset_rewrite_formulas_adjusted();
        gridcraft_model::reset_hinted_rewrite_cells();
        gridcraft_model::reset_hinted_band_copies();
        gridcraft_model::reset_hinted_pool_jobs();
        gridcraft_model::reset_move_cols_counters();
        gridcraft_model::reset_retained_charge_workers();
        gridcraft_model::reset_rows_moved();
        gridcraft_model::reset_used_range_counters();
        let started = Instant::now();
        s.execute(command, args).expect("the command");
        let read = gridcraft_model::rewrite_formulas_read();
        if matches!(kind, Structural::Areas) {
            assert!(gridcraft_model::rows_taken_cells() > 0, "the multi-area delete moves whole rows through `take_rows`");
            assert!(gridcraft_model::rows_put_cells() > 0, "and stores them back through `put_rows`");
        }
        if matches!(kind, Structural::MoveColumns) {
            assert_eq!(
                gridcraft_model::rewrite_formulas_in_place(),
                read,
                "the column move's rewrite takes every formula it reads through the structural pass"
            );
            assert_eq!(gridcraft_model::rewrite_formulas_adjusted(), read, "and rebuilds each changed tree once, in the rewrite");
            assert_eq!(gridcraft_model::hinted_rewrite_cells(), read, "every changed hinted formula is stored through the store's one-walk batch");
            assert_eq!(gridcraft_model::hinted_band_copies(), 0, "the touched bands arrive unique, so the rewrite patches them in place");
            assert_eq!(
                gridcraft_model::move_cols_copied_bands(),
                (rows as usize + 1).div_ceil(64),
                "every touched band is copied once for the undo snapshot"
            );
            assert!(gridcraft_model::hinted_pool_jobs() > 1, "the column move's rewrite runs its bands on the parked workers");
            assert!(gridcraft_model::retained_charge_workers() > 1, "the command's undo-history charge walks its bands on the parked workers");
            assert!(
                gridcraft_model::used_range_cached() > 0 && gridcraft_model::used_range_scans() == 0,
                "the column move reads the sheet's remembered column extent without walking its rows"
            );
            assert!(read > 0, "the column move reaches formulas");
            assert_eq!(
                gridcraft_model::move_cols_fused_rows(),
                rows as usize + 1,
                "each dense row gathers its window from one mutable walk and rotates those cells among themselves"
            );
            assert!(gridcraft_model::move_cols_parallel_chunks() > 1, "the 80 000-formula sheet splits its bands across workers");
            assert_eq!(
                gridcraft_model::move_cols_in_place_rows(),
                rows as usize + 1,
                "the dense rows of the sheet rotate their window values among the keys already in the row map"
            );
            assert_eq!(gridcraft_model::move_cols_reinserted_cells(), 0, "and no cell of the dense sheet leaves its tree");
            assert_eq!(
                gridcraft_model::move_cols_pair_slack(),
                0,
                "each worker's pair buffer is sized to the dense rows of its bands, with no spare pair pages"
            );
        }
        let d = s.doc().expect("a document");
        (started.elapsed(), d.calc.last_recalc_cells, read, (*d.wb).clone())
    };
    let before = || {
        let started = Instant::now();
        match kind {
            Structural::Areas => {
                wholesale(workbook, 0, Axis::Rows, &[(rows - 2, 1), (middle, 1)], false);
            }
            Structural::MoveColumns => {
                wholesale_move_columns(workbook, 1, 2, 8);
            }
        }
        started.elapsed()
    };
    // Timed twice and the second reported, so the number is the work and not first-touch pages.
    run();
    let (command, evaluated, read, result) = run();
    let recalculation = || {
        let mut wb = result.clone();
        let started = Instant::now();
        Calc::new().recalc_all(&mut wb);
        started.elapsed()
    };
    recalculation();
    let recalc = recalculation();
    before();
    let wholesale = before();
    // The column move's remaining edit terms, each timed on its own: the graph's plan over the
    // editable workbook, and the narrowed rewrite on the moved cells with that plan.
    let (edge, plan, rewrite, cells, resolve) = match kind {
        Structural::Areas => (Duration::ZERO, Duration::ZERO, Duration::ZERO, Duration::ZERO, Duration::ZERO),
        Structural::MoveColumns => {
            // The boundary check the command runs before it asks the graph for a plan: whether
            // the move would push the sheet's used extent off the last column.
            let time_edge = || {
                let started = Instant::now();
                let used = workbook.sheet(0).and_then(|sh| sh.used_range());
                (started.elapsed(), used)
            };
            time_edge();
            let edge = time_edge().0;
            assert!(edge < Duration::from_secs(5), "the used-range check is a scan of the sheet's rows");
            let mut calc = Calc::new();
            calc.recalc_all(&mut workbook.clone());
            let time_plan = || {
                let started = Instant::now();
                let plan = calc.column_move_plan(workbook, 0, 1, 2, 6);
                (started.elapsed(), plan)
            };
            time_plan();
            let (plan, hints) = time_plan();
            let moved = || {
                let mut wb = workbook.clone();
                if let Some(sheet) = wb.sheet_mut(0) {
                    sheet.cells.move_cols(1, 2, 6);
                }
                wb
            };
            let time_rewrite = || {
                let mut wb = moved();
                let edit = Rewrite::MoveColumns { from: 1, count: 2, before: 8 };
                gridcraft_model::reset_rewrite_formulas_read();
                gridcraft_model::reset_rewrite_formulas_adjusted();
                gridcraft_model::reset_hinted_rewrite_cells();
                gridcraft_model::reset_cell_update_calls();
                let started = Instant::now();
                wb.rewrite_refs_many_visiting("Data", std::slice::from_ref(&edit), &hints).expect("the planned rewrite");
                (
                    started.elapsed(),
                    gridcraft_model::rewrite_formulas_read(),
                    gridcraft_model::rewrite_formulas_adjusted(),
                    gridcraft_model::hinted_rewrite_cells(),
                    gridcraft_model::cell_update_calls(),
                )
            };
            time_rewrite();
            let (rewrite, read, adjusted, batched, updates) = time_rewrite();
            assert_eq!(read, hints[0].len(), "the rewrite reads the formulas the plan names");
            assert_eq!(adjusted, read, "and builds each changed tree once, in the rewrite");
            assert_eq!(batched, read, "storing them through the store's one-walk batch");
            assert_eq!(updates, 0, "with no per-cell update call");
            // What reading the rewritten formulas after the command pays: the trees were built
            // once in the rewrite, and a reader borrows the tree (`with_expr`) without a reference
            // count or an `Arc` clone per formula (printing the pending text is §96's deferred
            // cost, not this one).
            let resolve = || {
                let mut wb = moved();
                let edit = Rewrite::MoveColumns { from: 1, count: 2, before: 8 };
                wb.rewrite_refs_many_visiting("Data", std::slice::from_ref(&edit), &hints).expect("the planned rewrite");
                let formulas: Vec<_> =
                    wb.sheet(0).map(|sheet| hints[0].iter().filter_map(|&c| sheet.cell(c)?.formula.clone()).collect()).unwrap_or_default();
                let started = Instant::now();
                let resolved = formulas.iter().filter(|f| f.with_expr(|_| ()).is_some()).count();
                (started.elapsed(), resolved)
            };
            resolve();
            let (resolve, resolved) = resolve();
            assert_eq!(resolved, hints[0].len(), "every rewritten formula hands out its adjusted tree");
            // The cell window alone: the permutation of the block and the columns it displaces
            // (`CellStore::move_cols`), on a shared clone as the command runs it.
            let time_cells = || {
                let mut wb = workbook.clone();
                let started = Instant::now();
                if let Some(sheet) = wb.sheet_mut(0) {
                    sheet.cells.move_cols(1, 2, 6);
                }
                started.elapsed()
            };
            time_cells();
            let cells = time_cells();
            (edge, plan, rewrite, cells, resolve)
        }
    };
    Paid { command, wholesale, recalc, evaluated, read, edge, plan, rewrite, cells, resolve }
}

#[test]
fn the_app_structural_commands_pay_the_edit_and_not_the_workbook() {
    if std::env::var("CRAFT_BIG_APP").as_deref() != Ok("1") {
        eprintln!("skipped the app structural measurement; set CRAFT_BIG_APP=1 to run it");
        return;
    }
    for rows in [2_500, 5_000, 10_000, 20_000] {
        let workbook = big(rows);
        let total = formulas(&workbook);
        for kind in [Structural::Areas, Structural::MoveColumns] {
            let p = paid(&workbook, rows, kind);
            eprintln!(
                "app_line_rewrite: {:>6} rows, {:>6} formulas, {}: the command {:.1} ms against {:.1} ms through the \
                 wholesale walk and a whole recalculation (the whole recalculation alone {:.1} ms, {} of {} formulas \
                 evaluated, the rewrite read {} formulas; used range {:.1} ms, plan {:.1} ms, cell window {:.1} ms, \
                 rewrite {:.1} ms, first read {:.1} ms)",
                rows,
                total,
                kind.name(),
                ms(p.command),
                ms(p.wholesale),
                ms(p.recalc),
                p.evaluated,
                total,
                p.read,
                ms(p.edge),
                ms(p.plan),
                ms(p.cells),
                ms(p.rewrite),
                ms(p.resolve),
            );
            // Both structural commands rewrite only the formulas they reach now.
            assert!(
                ms(p.command) < ms(p.wholesale) * 0.9,
                "{} rows, {}: the command costs {:.1} ms against {:.1} ms with a whole recalculation",
                rows,
                kind.name(),
                ms(p.command),
                ms(p.wholesale)
            );
            assert!(p.evaluated < total, "{} rows, {}: the recalculation evaluated {} of {} formulas", rows, kind.name(), p.evaluated, total);
            assert!(p.read < total, "{} rows, {}: the rewrite read {} of {} formulas", rows, kind.name(), p.read, total);
        }
    }
}

#[test]
fn the_app_line_command_pays_the_line_and_not_the_workbook() {
    if std::env::var("CRAFT_BIG_APP").as_deref() != Ok("1") {
        eprintln!("skipped the app-line measurement; set CRAFT_BIG_APP=1 to run it");
        return;
    }
    let mut profiles = Vec::new();
    for rows in [2_500, 5_000, 10_000, 20_000] {
        let p = profile(rows);
        eprintln!(
            "app_line_rewrite: {:>6} rows, {:>6} formulas: the command {:.1} ms against {:.1} ms through the \
             wholesale walk and a whole recalculation (the recalculation alone {:.1} ms); the rewrite {:.1} ms \
             mid-line ({:.1} ms wholesale, {} of {} formulas read), {:.1} ms below the data ({} read)",
            p.rows,
            p.formulas,
            ms(p.command),
            ms(p.wholesale_command),
            ms(p.whole_recalc),
            ms(p.rewrite_narrowed),
            ms(p.rewrite_wholesale),
            p.read_narrowed,
            p.read_wholesale,
            ms(p.rewrite_below),
            p.read_below,
        );
        profiles.push(p);
    }
    for p in &profiles {
        assert_eq!(p.read_wholesale, p.formulas, "{} rows: the wholesale rewrite reads every formula", p.rows);
        // The recalculation follows the graph, so the command no longer pays a whole recalculation:
        // it stays well under the same edit through the wholesale walk.
        assert!(
            ms(p.command) * 2.0 < ms(p.wholesale_command),
            "{} rows: the command costs {:.1} ms against {:.1} ms with a whole recalculation",
            p.rows,
            ms(p.command),
            ms(p.wholesale_command)
        );
        // A line through the middle reaches the formulas below it and the ones that span it, never
        // the whole workbook.
        assert!(p.read_narrowed < p.formulas, "{} rows: the plan read {} of {} formulas", p.rows, p.read_narrowed, p.formulas);
        // A line below the data reaches nothing: the rewrite is the empty plan and two passes over
        // cells that hold neither a formula nor Python code, a fraction of the walk.
        assert_eq!(p.read_below, 0, "{} rows: a line below the data reads no formula", p.rows);
        assert!(
            ms(p.rewrite_below) * 2.0 < ms(p.rewrite_wholesale),
            "{} rows: the rewrite below the data costs {:.1} ms against {:.1} ms wholesale",
            p.rows,
            ms(p.rewrite_below),
            ms(p.rewrite_wholesale)
        );
    }
}
