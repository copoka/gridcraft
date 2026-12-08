//! An Insert/Delete Rows or Columns command and the replicated change set that says the same move
//! one document: both call the model's structural rule (`gridcraft_model::shift`), so the
//! resulting workbooks are equal.

use gridcraft_collab_adapter::{Axis as CollabAxis, Op, Replica, Role, SheetKey};
use gridcraft_engine::Session;
use gridcraft_model::Workbook;
use serde_json::{Value as Json, json};

/// A workbook with the constructs a structural edit has to carry: a formula, a merge outside the
/// table, a table, a floating object and a Python `xl(…)` literal.
fn document() -> Session {
    let mut s = Session::new();
    s.new_workbook();
    s.execute("range.setValues", json!({"range": "A1", "values": [["Region", "Qty"], ["East", 3], ["West", 5]]})).unwrap();
    s.execute("cell.set", json!({"cell": "D1", "input": "=SUM(B2:B3)"})).unwrap();
    s.execute("home.mergeCells", json!({"range": "C2:C3"})).unwrap();
    s.execute("insert.table", json!({"range": "A1:B3", "name": "Sales"})).unwrap();
    s.execute("insert.chart", json!({"range": "B1:B3", "type": "column", "at": "F2"})).unwrap();
    s.execute("python.set", json!({"cell": "E1", "code": "xl(\"A1:B3\").sum()"})).unwrap();
    s
}

fn workbook(s: &Session) -> Workbook {
    (*s.doc().unwrap().wb).clone()
}

/// Runs `command` on one document and applies `op` to a copy of the same document through a
/// replica, then asserts the two moved it the same way.
fn assert_same(command: &str, params: Json, op: Op) {
    let mut app = document();
    let before = workbook(&app);
    app.execute(command, params).unwrap();
    let by_command = workbook(&app);

    let mut replica = Replica::new("app", Role::Editor, before);
    replica.author(vec![op]).unwrap();

    assert_eq!(by_command, *replica.workbook(), "`{command}` and its change set moved different documents");
}

#[test]
fn insert_rows_moves_one_document() {
    assert_same("home.insertRows", json!({"rows": "2:2"}), Op::InsertLines { sheet: SheetKey(0), axis: CollabAxis::Rows, at: 1, count: 1 });
}

#[test]
fn insert_columns_moves_one_document() {
    assert_same("home.insertColumns", json!({"cols": "B:B"}), Op::InsertLines { sheet: SheetKey(0), axis: CollabAxis::Cols, at: 1, count: 1 });
}

#[test]
fn delete_rows_moves_one_document() {
    assert_same("home.deleteRows", json!({"rows": "2:2"}), Op::DeleteLines { sheet: SheetKey(0), axis: CollabAxis::Rows, at: 1, count: 1 });
}

#[test]
fn delete_columns_moves_one_document() {
    assert_same("home.deleteColumns", json!({"cols": "B:B"}), Op::DeleteLines { sheet: SheetKey(0), axis: CollabAxis::Cols, at: 1, count: 1 });
}
