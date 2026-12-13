//! TASK §8: the room's `.xlsx` commit opens in a third-party application.
//!
//! Two clients edit one room (a neutral relay replica plus `ann` and `bob`): `ann` inserts rows
//! on `Data`, `bob` edits a precedent, `ann` adds a `Summary` sheet and `bob` fills it with
//! cross-sheet formulas. The relay then commits the room to `.xlsx`. The file is handed to
//! LibreOffice, headless, which converts it to CSV twice — once as shown (values) and once with
//! the cell formulas — and to PDF. Every non-empty cell of every sheet is then compared with the
//! replica that committed it: the value LibreOffice computed or read, the formula text it
//! exported, the address of the cell and the sheet name. That is the third-party reading of
//! values, formulas and structure, not GridCraft's own reader.
//!
//! Env-gated rather than `#[ignore]`d: the check runs when the operator sets
//! `CRAFT_XLSX_OPEN=1` on a host with LibreOffice, and a plain `cargo test` returns at once and
//! says it skipped.

#![allow(clippy::disallowed_methods)] // a native-only check: processes, files and env

use std::fs;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::time::Instant;

use gridcraft_collab_adapter::{Axis, CellInput, Op, Replica, Role};
use gridcraft_core::{CellRef, Value};
use gridcraft_model::{Cell, Formula, Sheet, Workbook};

const ROWS: u32 = 20;
/// LibreOffice's Calc CSV filter: field separator `,`, text delimiter `"`, UTF-8, first line 1,
/// native format codes, no language override, ...
/// `... save as shown=false, export formulas=false, remove spaces=false, all sheets (-1)`.
const CSV_VALUES: &str = "csv:Text - txt - csv (StarCalc):44,34,76,1,,0,false,true,false,false,false,-1";
/// `... save as shown=false, export formulas=true, remove spaces=false, all sheets (-1)`.
const CSV_FORMULAS: &str = "csv:Text - txt - csv (StarCalc):44,34,76,1,,0,false,false,false,true,false,-1";

fn formula(sheet: &mut Sheet, row: u32, col: u32, text: String) {
    let at = CellRef::new(row, col);
    sheet.set_cell(at, Cell { value: Value::Empty, formula: Some(Arc::new(Formula::new(&text))), ..Default::default() });
}

fn text(sheet: &mut Sheet, row: u32, col: u32, value: String) {
    sheet.set_cell(CellRef::new(row, col), Cell::value(Value::text(value)));
}

fn number(sheet: &mut Sheet, row: u32, col: u32, value: f64) {
    sheet.set_cell(CellRef::new(row, col), Cell::value(Value::Number(value)));
}

/// `Data` (values and formulas) and `Calc` (formulas that read `Data`), the workbook the room
/// starts from before the two clients touch its shape.
fn workbook() -> Workbook {
    let mut workbook = Workbook::new();
    workbook.sheets[0] = Arc::new(Sheet::new("Data"));
    workbook.sheets.push(Arc::new(Sheet::new("Calc")));
    {
        let data = workbook.sheet_mut(0).expect("Data");
        for (col, name) in ["id", "amount", "gross", "label", "note"].iter().enumerate() {
            text(data, 0, col as u32, (*name).to_string());
        }
        for row in 1..=ROWS {
            let at = row + 1;
            number(data, row, 0, row as f64);
            number(data, row, 1, (row % 5 + 1) as f64);
            formula(data, row, 2, format!("=B{at}*2"));
            text(data, row, 3, format!("item-{row}"));
            text(data, row, 4, format!("note, {row}"));
        }
    }
    {
        let calc = workbook.sheet_mut(1).expect("Calc");
        for row in 1..=10u32 {
            let at = row + 1;
            formula(calc, row, 0, format!("=Data!B{at}"));
            formula(calc, row, 1, format!("=A{at}*3"));
            text(calc, row, 2, format!("calc {row}"));
        }
        formula(calc, 0, 3, "=SUM(A2:A11)".into());
    }
    workbook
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
    eprintln!("XLSX_OPEN filter={filter:?} took_ms={:.0}", started.elapsed().as_secs_f64() * 1000.0);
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
fn normalize_formula(text: &str, sheets: &[String]) -> String {
    let mut out = text.trim().trim_start_matches('=').replace('$', "");
    for name in sheets {
        out = out.replace(&format!("{name}."), &format!("{name}!"));
    }
    out
}

fn approx(actual: &str, expected: f64) -> bool {
    actual.trim().parse::<f64>().is_ok_and(|value| (value - expected).abs() <= 1e-9 * expected.abs().max(1.0))
}

#[test]
fn the_rooms_commit_opens_in_a_third_party_application() {
    if std::env::var("CRAFT_XLSX_OPEN").as_deref() != Ok("1") {
        eprintln!("skipped the third-party open; set CRAFT_XLSX_OPEN=1 on a host with LibreOffice");
        return;
    }

    // --- the room: a neutral relay and two clients on the same base commit
    let mut relay = Replica::new("relay", Role::Edit, workbook());
    let base = relay.commit().expect("the base workbook commits");
    let mut ann = Replica::from_commit("ann", Role::Edit, base.clone()).expect("ann joins the base");
    let mut bob = Replica::from_commit("bob", Role::Edit, base).expect("bob joins the base");
    let data = relay.sheet_key("Data").expect("Data");

    let deliver = |from: &mut Replica, ops: Vec<Op>, to: &mut [&mut Replica], back: &mut Replica| {
        let change = from.author(ops).expect("the client authors");
        assert_eq!(back.apply_remote(&change).expect("the relay applies").version, change.version);
        for peer in to {
            assert_eq!(peer.apply_remote(&change).expect("the peer applies").version, change.version);
        }
    };

    // ann inserts two rows in the middle of `Data`; formulas below move with their rows.
    deliver(&mut ann, vec![Op::InsertLines { sheet: data, axis: Axis::Rows, at: 5, count: 2 }], &mut [&mut bob], &mut relay);
    assert_eq!(ann.input_text(data, "C9").as_deref(), Some("=B9*2"), "the inserted rows moved the formula");
    assert_eq!(ann.input_text(data, "C8").as_deref(), Some("=B8*2"), "the row above moved too");
    assert!(ann.input_text(data, "C7").unwrap_or_default().is_empty(), "the inserted row is empty");
    assert_eq!(bob.input_text(data, "C9").as_deref(), Some("=B9*2"), "the peer saw the same shift");

    // bob edits a precedent that ann's formula reads.
    deliver(
        &mut bob,
        vec![Op::Cell { sheet: data, at: CellRef::parse("B2").expect("B2"), input: CellInput::Auto("99".into()) }],
        &mut [&mut ann],
        &mut relay,
    );
    assert_eq!(ann.value(data, "C2"), Some(Value::Number(198.0)), "the gross formula recalculated on the peer");

    // ann adds a sheet; bob fills it with values and formulas across sheets.
    let summary = ann.next_sheet_key();
    deliver(&mut ann, vec![Op::AddSheet { key: summary, name: "Summary".into() }], &mut [&mut bob], &mut relay);
    let fill = vec![
        Op::Cell { sheet: summary, at: CellRef::parse("A1").expect("A1"), input: CellInput::Auto("label".into()) },
        Op::Cell { sheet: summary, at: CellRef::parse("B1").expect("B1"), input: CellInput::Auto("total".into()) },
        Op::Cell { sheet: summary, at: CellRef::parse("A2").expect("A2"), input: CellInput::Auto("gross".into()) },
        Op::Cell { sheet: summary, at: CellRef::parse("B2").expect("B2"), input: CellInput::Auto("=Data!C2".into()) },
        Op::Cell { sheet: summary, at: CellRef::parse("A3").expect("A3"), input: CellInput::Auto("amount".into()) },
        Op::Cell { sheet: summary, at: CellRef::parse("B3").expect("B3"), input: CellInput::Auto("=Data!B2".into()) },
        Op::Cell { sheet: summary, at: CellRef::parse("A4").expect("A4"), input: CellInput::Auto("calc".into()) },
        Op::Cell { sheet: summary, at: CellRef::parse("B4").expect("B4"), input: CellInput::Auto("=Calc!B2".into()) },
        Op::Cell { sheet: summary, at: CellRef::parse("A5").expect("A5"), input: CellInput::Auto("summary-ok".into()) },
    ];
    deliver(&mut bob, fill, &mut [&mut ann], &mut relay);
    assert_eq!(ann.value(summary, "B4"), Some(Value::Number(297.0)), "the cross-sheet chain reached the peer");
    let (ann_version, bob_version) = (ann.version(), bob.version());

    // --- the room commits; the bytes are a plain `.xlsx` written by the room's own writer
    let started = Instant::now();
    let commit = relay.commit().expect("the room commits a .xlsx");
    let commit_ms = started.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(commit.version, ann_version);
    assert_eq!(commit.version, bob_version);
    assert_eq!(commit.keys, ann.sheet_keys(), "the commit keeps the room's key order");
    assert!(commit.bytes.starts_with(b"PK"), "the commit is a zip container");

    let root = std::env::temp_dir().join(format!("gridcraft-xlsx-open-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).expect("the check's directory");
    let file = root.join("room-commit.xlsx");
    fs::write(&file, &commit.bytes).expect("the commit is written");
    let values_dir = root.join("values");
    let formulas_dir = root.join("formulas");
    let pdf_dir = root.join("pdf");

    // --- LibreOffice reads it: values, formulas and a PDF rendering
    convert(&root.join("profile-values"), CSV_VALUES, &file, &values_dir);
    convert(&root.join("profile-formulas"), CSV_FORMULAS, &file, &formulas_dir);
    convert(&root.join("profile-pdf"), "pdf", &file, &pdf_dir);
    let pdf = pdf_dir.join("room-commit.pdf");
    let pdf_bytes = fs::read(&pdf).expect("LibreOffice rendered a PDF");
    assert!(pdf_bytes.starts_with(b"%PDF-"), "the PDF has a PDF header");
    assert!(pdf_bytes.len() > 1_000, "the PDF carries pages, not an empty stub");

    // --- every non-empty cell of every sheet is compared with the committing replica
    let names: Vec<String> = relay.workbook().sheets.iter().map(|sheet| sheet.name.clone()).collect();
    assert_eq!(names, ["Data", "Calc", "Summary"], "the commit holds the room's sheets in order");
    let mut listed: Vec<String> = fs::read_dir(&values_dir)
        .expect("the value CSVs")
        .map(|entry| entry.expect("an entry").file_name().into_string().expect("a UTF-8 name"))
        .collect();
    listed.sort();
    let mut expected: Vec<String> = names.iter().map(|name| format!("room-commit-{name}.csv")).collect();
    expected.sort();
    assert_eq!(listed, expected, "LibreOffice exported one CS file per sheet, by sheet name");

    let mut compared = 0usize;
    let mut formulas = 0usize;
    for sheet in relay.workbook().sheets.iter() {
        let values = read_csv(&values_dir.join(format!("room-commit-{}.csv", sheet.name)));
        let texts = read_csv(&formulas_dir.join(format!("room-commit-{}.csv", sheet.name)));
        for (at, cell) in sheet.cells.iter() {
            let shown = field(&values, at.row, at.col);
            let exported = field(&texts, at.row, at.col);
            if let Some(declared) = cell.formula.as_ref() {
                formulas += 1;
                assert_eq!(
                    normalize_formula(exported, &names),
                    normalize_formula(&declared.text, &names),
                    "{} at {}: LibreOffice exported the room's formula",
                    sheet.name,
                    at.a1()
                );
            }
            match &cell.value {
                Value::Empty => assert!(shown.is_empty(), "{} at {}: the cell is empty", sheet.name, at.a1()),
                Value::Number(value) => {
                    assert!(approx(shown, *value), "{} at {}: LibreOffice read {shown:?}, the replica holds {value}", sheet.name, at.a1())
                }
                Value::Text(value) => {
                    assert_eq!(shown, value.as_ref(), "{} at {}: LibreOffice read the room's text", sheet.name, at.a1())
                }
                other => panic!("{} at {}: unsupported value {other:?} in this check", sheet.name, at.a1()),
            }
            compared += 1;
        }
    }
    assert!(compared > 100, "the room's non-empty cells were compared ({compared})");
    assert!(formulas >= 40, "the formulas were compared ({formulas})");

    // The PDF's text layer is a second, layout-aware reading of the same file.
    if Command::new("pdftotext").arg(&pdf).arg(root.join("room-commit.txt")).status().is_ok_and(|status| status.success()) {
        let rendered = fs::read_to_string(root.join("room-commit.txt")).expect("the PDF text layer");
        assert!(rendered.contains("summary-ok"), "the added sheet's text is rendered by LibreOffice");
        assert!(rendered.contains("item-9"), "a data row is rendered by LibreOffice");
    }

    eprintln!(
        "XLSX_OPEN sheets={} cells={compared} formulas={formulas} commit_version={} commit_bytes={} commit_ms={commit_ms:.0}",
        names.len(),
        commit.version,
        commit.bytes.len(),
    );
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn the_csv_reader_handles_quotes_and_commas() {
    assert_eq!(fields("1,\"a, b\",\"say \"\"hi\"\"\""), ["1", "a, b", "say \"hi\""]);
    assert_eq!(normalize_formula("=$Data.B2*2", &["Data".into()]), normalize_formula("=Data!B2*2", &["Data".into()]));
}
