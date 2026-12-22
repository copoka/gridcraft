//! The five scenarios the collaboration branch ran with two replicas and a server, re-run here
//! as an in-process room: the ordered change sets are the seam, so a test can deliver them
//! directly. The names and the assertions are the branch's; only the transport is gone.

use gridcraft_collab_adapter::{
    ApplyError, Axis, CellInput, ChangeSet, DocumentImage, EditError, Op, Origin, Presence, PresenceKind, PresenceValue, Replica, Role, Room,
    SheetKeptDrawings, SheetKey, Snapshot, presence_kind,
};
use gridcraft_core::{CellError, CellRef, RangeRef, Value};
use gridcraft_model::{
    Anchor, AnchorMode, Cell, CellPicture, CfRule, Chart, ChartKind, CondFormat, Font, Formula, LegendPos, Orientation, PivotTable, Preserved,
    PreservedPart, PreservedXml, PyCode, Series, Style, Table, TableColumn, TotalsFn, Validation, ValidationKind, Workbook,
};
use std::sync::Arc;

fn key(index: u64) -> SheetKey {
    SheetKey(index)
}

fn at(a1: &str) -> CellRef {
    CellRef::parse(a1).expect("a cell address")
}

fn address(range: &str) -> RangeRef {
    RangeRef::parse(range).expect("a range address")
}

fn cell(sheet: u64, a1: &str, input: &str) -> Op {
    Op::Cell { sheet: key(sheet), at: at(a1), input: CellInput::Auto(input.to_string()) }
}

/// The authored set is applied by its author and delivered to the peer, as the room does.
fn commit(from: &mut Replica, to: &mut Replica, ops: Vec<Op>) {
    let change = from.author(ops).expect("the author commits");
    let applied = to.apply_remote(&change).expect("the peer applies");
    assert_eq!(applied.version, change.version);
}

fn undo(from: &mut Replica, to: &mut Replica) {
    let change = from.undo().expect("undo");
    assert_eq!(change.origin, Origin::Undo);
    to.apply_remote(&change).expect("the peer applies the undo");
}

fn redo(from: &mut Replica, to: &mut Replica) {
    let change = from.redo().expect("redo");
    assert_eq!(change.origin, Origin::Redo);
    to.apply_remote(&change).expect("the peer applies the redo");
}

#[test]
fn two_replicas_converge_on_cells_and_formulas() {
    let mut ann = Replica::blank("ann", Role::Edit);
    let mut bob = Replica::blank("bob", Role::Edit);

    commit(&mut ann, &mut bob, vec![cell(0, "A1", "42")]);
    assert_eq!(ann.value(key(0), "A1"), Some(Value::Number(42.0)), "the author sees it at once");
    assert_eq!(bob.value(key(0), "A1"), Some(Value::Number(42.0)));
    assert_eq!(ann.version(), 1);
    assert_eq!(bob.version(), 1);

    commit(&mut bob, &mut ann, vec![cell(0, "B1", "=A1*2")]);
    assert_eq!(ann.value(key(0), "B1"), Some(Value::Number(84.0)));
    assert_eq!(bob.value(key(0), "B1"), Some(Value::Number(84.0)));

    commit(&mut ann, &mut bob, vec![cell(0, "A1", "10")]);
    assert_eq!(ann.value(key(0), "B1"), Some(Value::Number(20.0)), "the dependent formula follows");
    assert_eq!(bob.value(key(0), "B1"), Some(Value::Number(20.0)));
    assert_eq!(ann.version(), 3);
    assert_eq!(bob.version(), 3);
}

#[test]
fn a_structural_command_lands_on_both_replicas() {
    let mut ann = Replica::blank("ann", Role::Edit);
    let mut bob = Replica::blank("bob", Role::Edit);

    commit(&mut ann, &mut bob, vec![cell(0, "A1", "3"), cell(0, "B1", "=Sheet1!A1*2")]);
    assert_eq!(bob.value(key(0), "B1"), Some(Value::Number(6.0)));

    commit(&mut ann, &mut bob, vec![Op::RenameSheet { sheet: key(0), name: "Renamed".into() }]);
    assert_eq!(ann.sheet_name(key(0)), Some("Renamed"));
    assert_eq!(bob.sheet_name(key(0)), Some("Renamed"));
    assert_eq!(ann.value(key(0), "B1"), Some(Value::Number(6.0)), "the formula follows the rename");
    assert_eq!(bob.value(key(0), "B1"), Some(Value::Number(6.0)));
    let formula = ann.workbook().sheet(0).and_then(|sheet| sheet.cell(at("B1"))).and_then(|cell| cell.formula.clone());
    assert_eq!(formula.map(|formula| formula.text.clone()), Some("Renamed!A1*2".into()));
    assert_eq!(ann.version(), 2);
    assert_eq!(bob.version(), 2);
}

#[test]
fn a_viewer_is_refused_locally_and_still_receives() {
    let mut ann = Replica::blank("ann", Role::Edit);
    let mut vic = Replica::blank("vic", Role::View);

    assert_eq!(vic.author(vec![cell(0, "A1", "1")]), Err(EditError::Viewer));
    commit(&mut ann, &mut vic, vec![cell(0, "A1", "7")]);
    assert_eq!(vic.value(key(0), "A1"), Some(Value::Number(7.0)));
    assert_eq!(vic.version(), 1);
}

#[test]
fn undo_reverses_only_the_actors_own_step() {
    let mut ann = Replica::blank("ann", Role::Edit);
    let mut bob = Replica::blank("bob", Role::Edit);

    commit(&mut ann, &mut bob, vec![cell(0, "A1", "5")]);
    commit(&mut bob, &mut ann, vec![cell(0, "B2", "9")]);
    assert_eq!(ann.value(key(0), "A1"), Some(Value::Number(5.0)));

    undo(&mut ann, &mut bob);
    assert_eq!(ann.value(key(0), "A1"), Some(Value::Empty));
    assert_eq!(bob.value(key(0), "A1"), Some(Value::Empty));
    assert_eq!(bob.value(key(0), "B2"), Some(Value::Number(9.0)), "bob's edit stays");
    assert_eq!(ann.version(), 3);

    // Nothing left to undo: the replica refuses and does not change.
    assert_eq!(ann.undo(), Err(EditError::NothingToUndo));
}

#[test]
fn redo_puts_the_step_back_on_every_replica() {
    let mut ann = Replica::blank("ann", Role::Edit);
    let mut bob = Replica::blank("bob", Role::Edit);

    commit(&mut ann, &mut bob, vec![cell(0, "A1", "5")]);
    undo(&mut ann, &mut bob);
    assert_eq!(ann.value(key(0), "A1"), Some(Value::Empty));
    assert_eq!(bob.value(key(0), "A1"), Some(Value::Empty));
    redo(&mut ann, &mut bob);
    assert_eq!(ann.value(key(0), "A1"), Some(Value::Number(5.0)));
    assert_eq!(bob.value(key(0), "A1"), Some(Value::Number(5.0)));
    assert_eq!(ann.version(), 3);
}

#[test]
fn a_merge_clears_every_cell_but_the_anchor_and_converges() {
    let mut ann = Replica::blank("ann", Role::Edit);
    let mut bob = Replica::blank("bob", Role::Edit);
    commit(&mut ann, &mut bob, vec![cell(0, "A1", "1"), cell(0, "B1", "2"), cell(0, "A2", "3"), cell(0, "B2", "4")]);

    let range = address("A1:B2");
    commit(&mut ann, &mut bob, vec![Op::Merge { sheet: key(0), range }]);
    assert_eq!(ann.value(key(0), "A1"), Some(Value::Number(1.0)), "the upper-left value survives");
    for address in ["B1", "A2", "B2"] {
        assert_eq!(ann.value(key(0), address), Some(Value::Empty));
        assert_eq!(bob.value(key(0), address), Some(Value::Empty));
    }
    assert_eq!(ann.workbook().sheet(0).map(|sheet| sheet.merges.clone()), Some(vec![range]));
    assert_eq!(bob.workbook().sheet(0).map(|sheet| sheet.merges.clone()), Some(vec![range]));

    commit(&mut ann, &mut bob, vec![Op::Unmerge { sheet: key(0), range }]);
    assert_eq!(ann.workbook().sheet(0).map(|sheet| sheet.merges.len()), Some(0));
    assert_eq!(bob.workbook().sheet(0).map(|sheet| sheet.merges.len()), Some(0));
}

#[test]
fn styles_pictures_and_python_cells_travel_by_value() {
    let mut ann = Replica::blank("ann", Role::Edit);
    let mut bob = Replica::blank("bob", Role::Edit);
    commit(&mut ann, &mut bob, vec![cell(0, "A1", "7")]);

    let bold = Style { font: Font { bold: true, ..Font::default() }, ..Style::default() };
    let picture = Arc::new(CellPicture { data: vec![9, 8, 7], mime: "image/png".into(), alt: "logo".into() });
    let code = PyCode::new("1 + 1");
    commit(
        &mut ann,
        &mut bob,
        vec![
            Op::SetStyle { sheet: key(0), at: at("A1"), style: Some(bold.clone()) },
            Op::SetPicture { sheet: key(0), at: at("B2"), picture: Some(Arc::clone(&picture)) },
            Op::SetPython { sheet: key(0), at: at("C3"), py: Some(code.clone()) },
        ],
    );

    for replica in [&ann, &bob] {
        let workbook = replica.workbook();
        let sheet = workbook.sheet(0).expect("a sheet");
        // The style is carried as a value and interned by the receiver, not by id.
        let styled = sheet.cell(at("A1")).expect("A1").style;
        assert!(workbook.styles.get(styled).font.bold);
        assert_eq!(sheet.cell_pictures.get(&at("B2")), Some(&picture));
        assert_eq!(sheet.cell(at("C3")).and_then(|cell| cell.py.as_deref()).map(|py| py.code.clone()), Some("1 + 1".to_owned()));
    }

    commit(
        &mut ann,
        &mut bob,
        vec![
            Op::SetStyle { sheet: key(0), at: at("A1"), style: None },
            Op::SetPicture { sheet: key(0), at: at("B2"), picture: None },
            Op::SetPython { sheet: key(0), at: at("C3"), py: None },
        ],
    );
    for replica in [&ann, &bob] {
        let workbook = replica.workbook();
        let sheet = workbook.sheet(0).expect("a sheet");
        let styled = sheet.cell(at("A1")).expect("A1").style;
        assert!(!workbook.styles.get(styled).font.bold, "the style cleared to the default");
        assert!(sheet.cell_pictures.is_empty(), "the picture cleared");
        assert!(sheet.cell(at("C3")).is_none_or(|cell| cell.py.is_none()), "the Python code cleared");
    }
}

#[test]
fn an_added_sheet_keeps_its_key_and_both_replicas_address_it() {
    let mut ann = Replica::blank("ann", Role::Edit);
    let mut bob = Replica::blank("bob", Role::Edit);
    let data = ann.next_sheet_key();
    commit(&mut ann, &mut bob, vec![Op::AddSheet { key: data, name: "Data".into() }]);
    assert_eq!(ann.sheet_name(data), Some("Data"));
    assert_eq!(bob.sheet_name(data), Some("Data"));
    assert_eq!(bob.sheet_key("Data"), Some(data));

    commit(&mut ann, &mut bob, vec![cell(data.0, "A1", "7")]);
    assert_eq!(ann.value(data, "A1"), Some(Value::Number(7.0)));
    assert_eq!(bob.value(data, "A1"), Some(Value::Number(7.0)));
}

#[test]
fn a_replayed_change_set_changes_nothing() {
    let mut ann = Replica::blank("ann", Role::Edit);
    let mut bob = Replica::blank("bob", Role::Edit);
    let change = ann.author(vec![cell(0, "A1", "5")]).expect("the author commits");
    bob.apply_remote(&change).expect("the peer applies");
    let replay = bob.apply_remote(&change).expect("a replay is ignored, not an error");
    assert!(replay.duplicate);
    assert_eq!(replay.version, 1);
    assert_eq!(bob.value(key(0), "A1"), Some(Value::Number(5.0)));
}

#[test]
fn a_version_gap_is_refused() {
    let mut bob = Replica::blank("bob", Role::Edit);
    let ahead = ChangeSet { version: 2, actor: "ann".into(), origin: Origin::Edit, ops: vec![cell(0, "A1", "5")], recalc: None };
    assert_eq!(bob.apply_remote(&ahead), Err(ApplyError::VersionGap { current: 0, got: 2 }));
    assert_eq!(bob.value(key(0), "A1"), Some(Value::Empty));
}

#[test]
fn undo_refuses_a_cell_a_peer_changed_since() {
    let mut ann = Replica::blank("ann", Role::Edit);
    let mut bob = Replica::blank("bob", Role::Edit);
    commit(&mut ann, &mut bob, vec![cell(0, "A1", "5")]);
    commit(&mut bob, &mut ann, vec![cell(0, "A1", "6")]);
    assert_eq!(ann.undo(), Err(EditError::CellChanged { sheet: key(0), at: at("A1") }));
    assert_eq!(ann.value(key(0), "A1"), Some(Value::Number(6.0)));
    assert_eq!(bob.value(key(0), "A1"), Some(Value::Number(6.0)));
}

/// A peer's set is marked against the history the same way whether it carries one cell or a mass
/// paste: a recorded cell the set wrote is touched, and a step the set did not write still undoes.
/// The paste is above the size at which the check indexes the set instead of scanning it per
/// recorded cell (`adapters.md` §Next 17), so this pins the two paths together.
#[test]
fn a_peer_paste_marks_the_recorded_cells_it_wrote_and_no_others() {
    let column = |col: u32, tag: &str| -> Vec<Op> {
        (0..64).map(|row| Op::Cell { sheet: key(0), at: CellRef::new(row, col), input: CellInput::Auto(format!("{tag}-{row}")) }).collect()
    };

    // A paste over one recorded column touches that step and leaves the other undoable.
    let mut ann = Replica::blank("ann", Role::Edit);
    let mut bob = Replica::blank("bob", Role::Edit);
    commit(&mut ann, &mut bob, column(0, "a"));
    commit(&mut ann, &mut bob, column(1, "b"));
    commit(&mut bob, &mut ann, column(0, "peer"));
    undo(&mut ann, &mut bob);
    assert_eq!(ann.value(key(0), "B1"), Some(Value::Empty), "the step the peer did not write undoes");
    assert_eq!(ann.undo(), Err(EditError::CellChanged { sheet: key(0), at: CellRef::new(0, 0) }));

    // A paste over part of a recorded step touches the whole step: undo is refused rather than
    // silently dropping the peer's cells.
    let mut ann = Replica::blank("ann", Role::Edit);
    let mut bob = Replica::blank("bob", Role::Edit);
    commit(&mut ann, &mut bob, column(0, "a"));
    commit(&mut bob, &mut ann, column(0, "peer")[..40].to_vec());
    assert_eq!(ann.undo(), Err(EditError::CellChanged { sheet: key(0), at: CellRef::new(0, 0) }));
    assert_eq!(ann.value(key(0), "A1"), Some(Value::Text("peer-0".into())));
}

#[test]
fn a_change_set_survives_the_wire() {
    let mut ann = Replica::blank("ann", Role::Edit);
    let mut bob = Replica::blank("bob", Role::Edit);
    let change = ann.author(vec![cell(0, "A1", "=1+2"), cell(0, "B1", "hello")]).expect("the author commits");
    let wire = serde_json::to_string(&change).expect("serialise");
    let received: ChangeSet = serde_json::from_str(&wire).expect("deserialise");
    bob.apply_remote(&received).expect("the peer applies the wire form");
    assert_eq!(bob.value(key(0), "A1"), Some(Value::Number(3.0)));
    assert_eq!(bob.value(key(0), "B1"), Some(Value::Text("hello".into())));
}

#[test]
fn undo_survives_a_recalculated_formula_result() {
    let mut ann = Replica::blank("ann", Role::Edit);
    let mut bob = Replica::blank("bob", Role::Edit);
    commit(&mut ann, &mut bob, vec![cell(0, "A1", "3")]);
    commit(&mut ann, &mut bob, vec![cell(0, "B1", "=A1*2")]);
    assert_eq!(ann.value(key(0), "B1"), Some(Value::Number(6.0)));

    commit(&mut bob, &mut ann, vec![cell(0, "A1", "4")]);
    assert_eq!(ann.value(key(0), "B1"), Some(Value::Number(8.0)), "only the cached result moved");

    undo(&mut ann, &mut bob);
    assert_eq!(ann.value(key(0), "B1"), Some(Value::Empty));
    assert_eq!(bob.value(key(0), "B1"), Some(Value::Empty));
    assert_eq!(ann.value(key(0), "A1"), Some(Value::Number(4.0)), "bob's edit stays");
}

#[test]
fn undo_refuses_a_peer_write_that_returned_to_the_recorded_value() {
    let mut ann = Replica::blank("ann", Role::Edit);
    let mut bob = Replica::blank("bob", Role::Edit);
    commit(&mut ann, &mut bob, vec![cell(0, "A1", "5")]);
    commit(&mut bob, &mut ann, vec![cell(0, "A1", "6")]);
    commit(&mut bob, &mut ann, vec![cell(0, "A1", "5")]);

    assert_eq!(ann.undo(), Err(EditError::CellChanged { sheet: key(0), at: at("A1") }));
    assert_eq!(ann.value(key(0), "A1"), Some(Value::Number(5.0)), "bob's write stays");
}

#[test]
fn a_remote_rename_starts_a_new_history() {
    let mut ann = Replica::blank("ann", Role::Edit);
    let mut bob = Replica::blank("bob", Role::Edit);
    commit(&mut ann, &mut bob, vec![cell(0, "A1", "3"), cell(0, "B1", "=Sheet1!A1*2")]);
    commit(&mut bob, &mut ann, vec![Op::RenameSheet { sheet: key(0), name: "Data".into() }]);

    assert_eq!(ann.undo(), Err(EditError::NothingToUndo), "the saved references would come back as #REF!");
    assert_eq!(ann.value(key(0), "B1"), Some(Value::Number(6.0)));
    let formula = ann.workbook().sheet(0).and_then(|sheet| sheet.cell(at("B1"))).and_then(|cell| cell.formula.clone());
    assert_eq!(formula.map(|formula| formula.text.clone()), Some("Data!A1*2".into()));
}

#[test]
fn undo_restores_a_cell_picture_the_write_removed() {
    let picture = Arc::new(CellPicture { data: vec![1, 2, 3], mime: "image/png".into(), alt: "a chart".into() });
    let mut wb = Workbook::new();
    wb.sheet_mut(0).expect("the blank workbook has a sheet").set_picture(at("A1"), Arc::clone(&picture));
    let mut ann = Replica::new("ann", Role::Edit, wb.clone());
    let mut bob = Replica::new("bob", Role::Edit, wb);

    commit(&mut ann, &mut bob, vec![cell(0, "A1", "9")]);
    assert_eq!(ann.value(key(0), "A1"), Some(Value::Number(9.0)));
    assert!(ann.workbook().sheet(0).is_some_and(|sheet| sheet.cell_pictures.is_empty()), "the write removes the picture");

    undo(&mut ann, &mut bob);
    assert_eq!(ann.value(key(0), "A1"), Some(Value::Error(CellError::Value)), "the picture's fallback is back");
    assert_eq!(ann.workbook().sheet(0).and_then(|sheet| sheet.cell_pictures.get(&at("A1"))), Some(&picture));
    assert_eq!(bob.workbook().sheet(0).and_then(|sheet| sheet.cell_pictures.get(&at("A1"))), Some(&picture));
}

#[test]
fn inserted_rows_shift_cells_and_references_on_both_replicas() {
    let mut ann = Replica::blank("ann", Role::Edit);
    let mut bob = Replica::blank("bob", Role::Edit);
    commit(&mut ann, &mut bob, vec![cell(0, "A1", "7"), cell(0, "B2", "=A1*2")]);
    assert_eq!(bob.value(key(0), "B2"), Some(Value::Number(14.0)));

    commit(&mut ann, &mut bob, vec![Op::InsertLines { sheet: key(0), axis: Axis::Rows, at: 0, count: 1 }]);
    for replica in [&ann, &bob] {
        assert_eq!(replica.value(key(0), "A1"), Some(Value::Empty), "the inserted row is blank");
        assert_eq!(replica.value(key(0), "A2"), Some(Value::Number(7.0)), "the content moved down");
        assert_eq!(replica.value(key(0), "B3"), Some(Value::Number(14.0)), "the formula followed its cell and reference");
    }
    let formula = bob.workbook().sheet(0).and_then(|sheet| sheet.cell(at("B3"))).and_then(|cell| cell.formula.clone());
    assert_eq!(formula.map(|formula| formula.text.clone()), Some("A2*2".into()));
    assert_eq!(ann.version(), 2);
    assert_eq!(bob.version(), 2);
}

#[test]
fn deleted_rows_remove_content_and_shrink_references() {
    let mut ann = Replica::blank("ann", Role::Edit);
    let mut bob = Replica::blank("bob", Role::Edit);
    commit(&mut ann, &mut bob, vec![cell(0, "A1", "1"), cell(0, "A2", "2"), cell(0, "A3", "3"), cell(0, "B1", "=SUM(A1:A3)")]);
    assert_eq!(bob.value(key(0), "B1"), Some(Value::Number(6.0)));

    commit(&mut ann, &mut bob, vec![Op::DeleteLines { sheet: key(0), axis: Axis::Rows, at: 1, count: 1 }]);
    for replica in [&ann, &bob] {
        assert_eq!(replica.value(key(0), "A2"), Some(Value::Number(3.0)), "the row below moved up");
        assert_eq!(replica.value(key(0), "A3"), Some(Value::Empty));
        assert_eq!(replica.value(key(0), "B1"), Some(Value::Number(4.0)), "the deleted row left the sum");
    }
    let formula = ann.workbook().sheet(0).and_then(|sheet| sheet.cell(at("B1"))).and_then(|cell| cell.formula.clone());
    assert_eq!(formula.map(|formula| formula.text.clone()), Some("SUM(A1:A2)".into()));
}

#[test]
fn inserted_columns_shift_cells_and_references_on_both_replicas() {
    let mut ann = Replica::blank("ann", Role::Edit);
    let mut bob = Replica::blank("bob", Role::Edit);
    commit(&mut ann, &mut bob, vec![cell(0, "A1", "1"), cell(0, "B1", "2"), cell(0, "C1", "=A1+B1")]);
    commit(&mut ann, &mut bob, vec![Op::InsertLines { sheet: key(0), axis: Axis::Cols, at: 1, count: 1 }]);
    for replica in [&ann, &bob] {
        assert_eq!(replica.value(key(0), "B1"), Some(Value::Empty));
        assert_eq!(replica.value(key(0), "C1"), Some(Value::Number(2.0)));
        assert_eq!(replica.value(key(0), "D1"), Some(Value::Number(3.0)));
    }
    let formula = bob.workbook().sheet(0).and_then(|sheet| sheet.cell(at("D1"))).and_then(|cell| cell.formula.clone());
    assert_eq!(formula.map(|formula| formula.text.clone()), Some("A1+C1".into()));
}

#[test]
fn a_deleted_sheet_leaves_a_reference_error_and_keeps_the_other_keys() {
    let mut ann = Replica::blank("ann", Role::Edit);
    let mut bob = Replica::blank("bob", Role::Edit);
    let data = ann.next_sheet_key();
    commit(&mut ann, &mut bob, vec![Op::AddSheet { key: data, name: "Data".into() }]);
    commit(&mut ann, &mut bob, vec![cell(data.0, "A1", "5"), cell(0, "B1", "=Data!A1")]);
    assert_eq!(bob.value(key(0), "B1"), Some(Value::Number(5.0)));

    commit(&mut ann, &mut bob, vec![Op::DeleteSheet { sheet: data }]);
    for replica in [&ann, &bob] {
        assert_eq!(replica.value(key(0), "B1"), Some(Value::Error(CellError::Ref)));
        assert_eq!(replica.sheet_name(data), None);
    }
    assert_eq!(bob.sheet_key("Data"), None);
    assert_eq!(bob.sheet_key("Sheet1"), Some(key(0)), "the remaining sheet keeps its key");
    assert_eq!(bob.value(key(0), "B1"), Some(Value::Error(CellError::Ref)));
}

#[test]
fn a_moved_sheet_keeps_its_key_and_its_references() {
    let mut ann = Replica::blank("ann", Role::Edit);
    let mut bob = Replica::blank("bob", Role::Edit);
    let data = ann.next_sheet_key();
    commit(&mut ann, &mut bob, vec![Op::AddSheet { key: data, name: "Data".into() }]);
    commit(&mut ann, &mut bob, vec![cell(data.0, "A1", "5"), cell(0, "B1", "=Data!A1")]);

    commit(&mut ann, &mut bob, vec![Op::MoveSheet { sheet: data, to: 0 }]);
    for replica in [&ann, &bob] {
        assert_eq!(replica.document().sheet_key_at(0), Some(data));
        assert_eq!(replica.sheet_key("Data"), Some(data), "the key, not the index, addresses the sheet");
        assert_eq!(replica.value(key(0), "B1"), Some(Value::Number(5.0)), "a move does not rewrite references");
    }
}

#[test]
fn a_structural_undo_restores_the_deleted_row_on_every_replica() {
    let mut ann = Replica::blank("ann", Role::Edit);
    let mut bob = Replica::blank("bob", Role::Edit);
    commit(&mut ann, &mut bob, vec![cell(0, "A1", "1"), cell(0, "A2", "2")]);
    commit(&mut ann, &mut bob, vec![Op::DeleteLines { sheet: key(0), axis: Axis::Rows, at: 0, count: 1 }]);
    assert_eq!(bob.value(key(0), "A1"), Some(Value::Number(2.0)));

    undo(&mut ann, &mut bob);
    for replica in [&ann, &bob] {
        assert_eq!(replica.value(key(0), "A1"), Some(Value::Number(1.0)));
        assert_eq!(replica.value(key(0), "A2"), Some(Value::Number(2.0)));
    }

    redo(&mut ann, &mut bob);
    for replica in [&ann, &bob] {
        assert_eq!(replica.value(key(0), "A1"), Some(Value::Number(2.0)));
        assert_eq!(replica.value(key(0), "A2"), Some(Value::Empty));
    }
}

#[test]
fn a_structural_undo_is_refused_after_a_peer_write() {
    let mut ann = Replica::blank("ann", Role::Edit);
    let mut bob = Replica::blank("bob", Role::Edit);
    commit(&mut ann, &mut bob, vec![cell(0, "A1", "1"), cell(0, "A2", "2")]);
    commit(&mut ann, &mut bob, vec![Op::DeleteLines { sheet: key(0), axis: Axis::Rows, at: 0, count: 1 }]);
    commit(&mut bob, &mut ann, vec![cell(0, "B1", "9")]);

    assert_eq!(ann.undo(), Err(EditError::StructureChanged));
    assert_eq!(ann.value(key(0), "A1"), Some(Value::Number(2.0)), "bob's document stays as it is");
    assert_eq!(ann.value(key(0), "B1"), Some(Value::Number(9.0)));
}

#[test]
fn a_structural_change_set_and_its_undo_survive_the_wire() {
    let mut ann = Replica::blank("ann", Role::Edit);
    let mut bob = Replica::blank("bob", Role::Edit);
    commit(&mut ann, &mut bob, vec![cell(0, "A1", "1"), cell(0, "A2", "2")]);

    let insert = ann.author(vec![Op::InsertLines { sheet: key(0), axis: Axis::Rows, at: 1, count: 1 }]).expect("insert");
    let wire = serde_json::to_string(&insert).expect("serialise");
    let received: ChangeSet = serde_json::from_str(&wire).expect("deserialise");
    bob.apply_remote(&received).expect("the peer applies the structural set");

    let undo = ann.undo().expect("undo the insert");
    let wire = serde_json::to_string(&undo).expect("serialise the image");
    let received: ChangeSet = serde_json::from_str(&wire).expect("deserialise the image");
    bob.apply_remote(&received).expect("the peer applies the structural undo");
    for replica in [&ann, &bob] {
        assert_eq!(replica.value(key(0), "A1"), Some(Value::Number(1.0)));
        assert_eq!(replica.value(key(0), "A2"), Some(Value::Number(2.0)));
    }
}

#[test]
fn the_last_visible_sheet_cannot_be_deleted() {
    let mut bob = Replica::blank("bob", Role::Edit);
    let delete = ChangeSet { version: 1, actor: "ann".into(), origin: Origin::Edit, ops: vec![Op::DeleteSheet { sheet: key(0) }], recalc: None };
    assert_eq!(bob.apply_remote(&delete), Err(ApplyError::LastSheet));
    assert_eq!(bob.sheet_key("Sheet1"), Some(key(0)));
    assert_eq!(bob.version(), 0);
}

#[test]
fn a_reversed_range_is_refused_before_it_can_underflow() {
    let mut bob = Replica::blank("bob", Role::Edit);
    let reversed = RangeRef { start: CellRef::new(1, 0), end: CellRef::new(0, 0) };
    let merge =
        ChangeSet { version: 1, actor: "ann".into(), origin: Origin::Edit, ops: vec![Op::Merge { sheet: key(0), range: reversed }], recalc: None };
    assert_eq!(bob.apply_remote(&merge), Err(ApplyError::InvalidRange(reversed)));
    let unmerge =
        ChangeSet { version: 1, actor: "ann".into(), origin: Origin::Edit, ops: vec![Op::Unmerge { sheet: key(0), range: reversed }], recalc: None };
    assert_eq!(bob.apply_remote(&unmerge), Err(ApplyError::InvalidRange(reversed)));
    assert_eq!(bob.workbook().sheet(0).map(|sheet| sheet.merges.len()), Some(0));
}

#[test]
fn presence_is_latest_wins_per_peer_and_kind() {
    let mut room = Room::new();
    room.join("ann", Role::Edit);
    room.join("bob", Role::View);

    room.announce("ann", PresenceValue::Cursor(at("A1"))).expect("a cursor");
    room.announce("ann", PresenceValue::Cursor(at("B2"))).expect("a newer cursor replaces it");
    room.announce("ann", PresenceValue::Selection(address("A1:C3"))).expect("a selection is its own kind");
    room.announce("bob", PresenceValue::Cursor(at("C3"))).expect("a viewer has presence");

    assert_eq!(room.presence().get("ann", PresenceKind::Cursor), Some(&PresenceValue::Cursor(at("B2"))));
    assert_eq!(room.presence().get("ann", PresenceKind::Selection), Some(&PresenceValue::Selection(address("A1:C3"))));
    assert_eq!(room.presence().get("bob", PresenceKind::Cursor), Some(&PresenceValue::Cursor(at("C3"))));
    assert_eq!(room.presence().peers(), vec!["ann", "bob"]);
}

#[test]
fn presence_never_touches_the_document_or_its_version() {
    let mut room = Room::new();
    room.join("ann", Role::Edit);
    let mut ann = Replica::blank("ann", Role::Edit);
    let mut bob = Replica::blank("bob", Role::Edit);
    commit(&mut ann, &mut bob, vec![cell(0, "A1", "1")]);

    let image = ann.document().image();
    room.announce("ann", PresenceValue::Sheet(key(0))).expect("presence");
    room.announce("ann", PresenceValue::Viewport { top: at("A1"), rows: 20, cols: 8 }).expect("presence");

    assert_eq!(ann.version(), 1, "presence does not advance the document version");
    assert_eq!(ann.document().image(), image, "presence never enters the document");
}

#[test]
fn a_viewer_has_presence_but_the_relay_refuses_its_write() {
    let mut room = Room::new();
    room.join("ann", Role::Edit);
    room.join("vic", Role::View);
    room.announce("vic", PresenceValue::Cursor(at("D4"))).expect("a viewer may send presence");

    let forged = ChangeSet { version: 1, actor: "ann".into(), origin: Origin::Edit, ops: vec![cell(0, "A1", "9")], recalc: None };
    assert_eq!(room.submit("vic", forged), Err(ApplyError::Forbidden("vic".into())));
    assert_eq!(room.presence().get("vic", PresenceKind::Cursor), Some(&PresenceValue::Cursor(at("D4"))), "the viewer stays visible");
}

#[test]
fn the_relay_takes_the_author_from_the_session_not_the_change_set() {
    let mut room = Room::new();
    room.join("ann", Role::Edit);
    room.join("vic", Role::View);

    let change = ChangeSet { version: 1, actor: "vic".into(), origin: Origin::Edit, ops: vec![cell(0, "A1", "7")], recalc: None };
    let accepted = room.submit("ann", change).expect("the session author writes");
    assert_eq!(accepted.actor, "ann", "the body's author is not trusted");
}

#[test]
fn a_revoked_peer_loses_its_write_and_its_presence() {
    let mut room = Room::new();
    room.join("ann", Role::Edit);
    room.announce("ann", PresenceValue::Cursor(at("A1"))).expect("presence");

    room.revoke("ann");
    assert_eq!(room.role("ann"), None);
    assert!(room.presence().peers().is_empty(), "revocation clears presence");

    let change = ChangeSet { version: 1, actor: "ann".into(), origin: Origin::Edit, ops: vec![cell(0, "A1", "1")], recalc: None };
    assert_eq!(room.submit("ann", change), Err(ApplyError::NotInSession("ann".into())));
    assert_eq!(room.announce("ann", PresenceValue::Cursor(at("A2"))), Err(ApplyError::NotInSession("ann".into())));
}

#[test]
fn a_joining_peer_receives_the_presence_of_the_others() {
    let mut room = Room::new();
    room.join("ann", Role::Edit);
    room.join("bob", Role::Edit);
    room.join("vic", Role::View);
    room.announce("ann", PresenceValue::Cursor(at("A1"))).expect("presence");
    room.announce("ann", PresenceValue::Selection(address("A1:B2"))).expect("presence");
    room.announce("bob", PresenceValue::Sheet(key(0))).expect("presence");

    let snapshot = room.snapshot_for("vic").expect("a viewer is handed presence on join");
    assert_eq!(snapshot.len(), 3);
    assert!(snapshot.iter().all(|(peer, _)| peer != "vic"), "a joiner does not receive its own stale entries");
    assert!(snapshot.contains(&("ann".into(), PresenceValue::Cursor(at("A1")))));
    assert!(snapshot.contains(&("bob".into(), PresenceValue::Sheet(key(0)))));
}

#[test]
fn a_silent_peer_expires_after_the_ttl() {
    let mut presence = Presence::default();
    presence.announce("ann", PresenceValue::Cursor(at("A1")));
    presence.announce("bob", PresenceValue::Cursor(at("B1")));
    presence.touch("ann", 10);
    presence.touch("bob", 20);

    presence.expire(39, 30);
    assert!(presence.get("ann", PresenceKind::Cursor).is_some(), "under the ttl");
    presence.expire(40, 30);
    assert!(presence.get("ann", PresenceKind::Cursor).is_none(), "silent for the full ttl");
    assert!(presence.get("bob", PresenceKind::Cursor).is_some(), "bob is newer");
}

#[test]
fn the_relay_refuses_a_reserved_op_from_an_editor() {
    let mut room = Room::new();
    room.join("ann", Role::Edit);
    let change = ChangeSet {
        version: 1,
        actor: "ann".into(),
        origin: Origin::Undo,
        ops: vec![Op::RestoreCell { sheet: key(0), at: at("A1"), cell: None, picture: None }],
        recalc: None,
    };
    assert_eq!(room.submit("ann", change), Err(ApplyError::ReservedOp));
}

#[test]
fn a_rename_after_undo_rewrites_the_restored_formula() {
    // An undo restores a formula whose parsed tree was stripped by normalization; `Formula::expr`
    // re-parses the text, so a later rename still follows the sheet on every replica.
    let mut ann = Replica::blank("ann", Role::Edit);
    let mut bob = Replica::blank("bob", Role::Edit);
    commit(&mut ann, &mut bob, vec![cell(0, "A1", "5")]);
    commit(&mut ann, &mut bob, vec![cell(0, "B1", "=Sheet1!A1*2")]);
    commit(&mut ann, &mut bob, vec![cell(0, "B1", "99")]);
    undo(&mut ann, &mut bob);
    assert_eq!(ann.value(key(0), "B1"), Some(Value::Number(10.0)));

    commit(&mut ann, &mut bob, vec![Op::RenameSheet { sheet: key(0), name: "Data".into() }]);
    let text = |replica: &Replica| {
        replica.workbook().sheet(0).and_then(|sheet| sheet.cell(at("B1"))).and_then(|cell| cell.formula.clone()).map(|formula| formula.text.clone())
    };
    assert_eq!(text(&ann), Some("Data!A1*2".into()));
    assert_eq!(text(&bob), Some("Data!A1*2".into()));
}

#[test]
fn a_commit_round_trips_values_formulas_merges_and_sheet_keys() {
    let mut ann = Replica::blank("ann", Role::Edit);
    let mut bob = Replica::blank("bob", Role::Edit);
    commit(&mut ann, &mut bob, vec![cell(0, "A1", "42"), cell(0, "B1", "=A1*2")]);
    commit(&mut ann, &mut bob, vec![Op::Merge { sheet: key(0), range: address("C1:D1") }]);
    commit(&mut ann, &mut bob, vec![Op::AddSheet { key: key(7), name: "Data".into() }]);

    let saved = ann.commit().expect("the workbook saves as .xlsx");
    assert_eq!(saved.version, 3);
    assert_eq!(saved.keys, vec![key(0), key(7)]);

    let joiner = Replica::from_commit("cat", Role::Edit, saved).expect("the snapshot opens");
    assert_eq!(joiner.version(), 3);
    assert_eq!(joiner.sheet_key("Data"), Some(key(7)), "sheet keys travel beside the file");
    assert_eq!(joiner.value(key(0), "A1"), Some(Value::Number(42.0)));
    assert_eq!(joiner.value(key(0), "B1"), Some(Value::Number(84.0)), "the formula recalculates");
    assert_eq!(joiner.workbook().sheet(0).map(|sheet| sheet.merges.clone()), Some(vec![address("C1:D1")]));
}

/// A workbook with the modelled features a commit has to carry: a bold header row, a table, a
/// chart, a pivot, a conditional format, a list validation and print settings.
fn rich_workbook() -> Workbook {
    let mut workbook = Workbook::new();
    let bold = Style { font: Font { bold: true, ..Font::default() }, ..Style::default() };
    let bold_id = workbook.styles.intern(bold.clone());
    {
        let sheet = workbook.sheet_mut(0).expect("a sheet");
        for (col, name) in ["Alpha", "Beta", "Gamma"].into_iter().enumerate() {
            sheet.cells.set(CellRef::new(0, col as u32), Cell::styled(Value::text(name), bold_id));
        }
        for (offset, (a, b, c)) in [(10.0, 1.0, 100.0), (20.0, 2.0, 200.0), (30.0, 3.0, 300.0), (40.0, 4.0, 400.0)].into_iter().enumerate() {
            let row = offset as u32 + 1;
            sheet.cells.set(CellRef::new(row, 0), Cell::value(Value::Number(a)));
            sheet.cells.set(CellRef::new(row, 1), Cell::value(Value::Number(b)));
            sheet.cells.set(CellRef::new(row, 2), Cell::value(Value::Number(c)));
        }
        sheet.tables.push(table());
        sheet.charts.push(chart(1, "F2", AnchorMode::MoveAndSize, 320.0, 200.0));
        sheet.pivots.push(PivotTable {
            id: 1,
            name: "PivotTable1".into(),
            source: "Sheet1!$A$1:$C$5".into(),
            anchor: at("H1"),
            last_range: Some(address("H1:J6")),
            ..Default::default()
        });
        sheet.cond_formats.push(CondFormat {
            ranges: vec![address("B2:B5")],
            rule: CfRule::Expression { formula: "B2>2".into(), style: Box::new(bold.clone()) },
            priority: 1,
            stop_if_true: false,
        });
        sheet.validations.push(Validation {
            ranges: vec![address("C2:C5")],
            kind: ValidationKind::List,
            f1: "\"low,high\"".into(),
            ..Default::default()
        });
        sheet.print.orientation = Orientation::Landscape;
        sheet.print.paper = "A4".into();
        sheet.print.print_area = Some(address("A1:C5"));
        sheet.print.title_rows = Some((0, 0));
        sheet.print.header = "&CPage &P of &N".into();
        sheet.print.footer = "GridCraft".into();
    }

    workbook
}

/// TASK §6: the commit carries the workbook's modelled features, not just its values. A room that
/// has a table, a chart, a pivot, conditional formatting, validation, a styled cell and print
/// settings hands all of them to the next process through the same `.xlsx` the cabinet stores.
fn assert_rich_features_survive(workbook: &Workbook) {
    let sheet = workbook.sheet(0).expect("a sheet");
    let styled = sheet.cell(at("A1")).expect("A1").style;
    assert!(workbook.styles.get(styled).font.bold, "the cell's bold style survives");

    assert_eq!(sheet.tables.len(), 1, "the table survives");
    assert_eq!(sheet.tables[0].name, "Table1");
    assert_eq!(sheet.tables[0].range, address("A1:C5"));
    assert_eq!(sheet.tables[0].style, "TableStyleMedium2");
    assert_eq!(sheet.tables[0].columns.iter().map(|column| column.name.as_str()).collect::<Vec<_>>(), vec!["Alpha", "Beta", "Gamma"]);

    assert_eq!(sheet.charts.len(), 1, "the chart survives");
    assert_eq!(sheet.charts[0].kind, ChartKind::ColumnClustered);
    assert_eq!(sheet.charts[0].anchor.cell, at("F2"));
    assert_eq!(sheet.charts[0].series[0].values, "Sheet1!$A$1:$A$5");

    assert_eq!(sheet.pivots.len(), 1, "the pivot survives");
    assert_eq!(sheet.pivots[0].name, "PivotTable1");
    assert_eq!(sheet.pivots[0].source, "Sheet1!$A$1:$C$5");
    assert_eq!(sheet.pivots[0].anchor, at("H1"));
    assert_eq!(sheet.pivots[0].last_range, Some(address("H1:J6")));

    assert_page_features_survive(sheet);
}

fn assert_page_features_survive(sheet: &gridcraft_model::Sheet) {
    assert_eq!(sheet.cond_formats.len(), 1, "the conditional format survives");
    assert_eq!(sheet.cond_formats[0].ranges, vec![address("B2:B5")]);
    match &sheet.cond_formats[0].rule {
        CfRule::Expression { formula, style } => {
            assert_eq!(formula, "B2>2");
            assert!(style.font.bold);
        }
        other => panic!("the rule changed shape: {other:?}"),
    }

    assert_eq!(sheet.validations.len(), 1, "the data validation survives");
    assert_eq!(sheet.validations[0].ranges, vec![address("C2:C5")]);
    assert_eq!(sheet.validations[0].kind, ValidationKind::List);
    assert_eq!(sheet.validations[0].f1, "\"low,high\"");

    assert_eq!(sheet.print.orientation, Orientation::Landscape, "the page setup survives");
    assert_eq!(sheet.print.paper, "A4");
    assert_eq!(sheet.print.print_area, Some(address("A1:C5")));
    assert_eq!(sheet.print.title_rows, Some((0, 0)));
    assert_eq!(sheet.print.header, "&CPage &P of &N");
    assert_eq!(sheet.print.footer, "GridCraft");
}

#[test]
fn a_commit_keeps_styles_tables_charts_pivots_and_print_settings() {
    let ann = Replica::new("ann", Role::Edit, rich_workbook());
    let saved = ann.commit().expect("the rich workbook saves as .xlsx");
    let joiner = Replica::from_commit("cat", Role::Edit, saved).expect("the snapshot opens");
    assert_rich_features_survive(joiner.workbook());
}

/// TASK §2: a change set carries the operations, not the workbook. A single cell stays a small
/// message even when the document it belongs to is large enough that a whole-file set would show.
#[test]
fn one_cell_change_set_is_not_the_workbook() {
    let mut workbook = Workbook::new();
    {
        let sheet = workbook.sheet_mut(0).expect("a sheet");
        for row in 0..500u32 {
            for col in 0..5u32 {
                sheet.cells.set(CellRef::new(row, col), Cell::value(Value::Number(f64::from(row * 5 + col))));
            }
        }
    }
    let mut ann = Replica::new("ann", Role::Edit, workbook);
    let change = ann.author(vec![cell(0, "A1", "7")]).expect("the author commits");
    let wire = serde_json::to_string(&change).expect("serialise");
    let saved = ann.commit().expect("the workbook saves");

    assert_eq!(change.ops.len(), 1, "one edit is one operation");
    assert!(wire.len() < 4_096, "one cell's change set stays a small message: {} bytes", wire.len());
    assert!(wire.len() < saved.bytes.len(), "the set ({} bytes) is not the workbook ({} bytes)", wire.len(), saved.bytes.len());
}

#[test]
fn a_reconnecting_replica_applies_only_the_missed_sets() {
    let mut ann = Replica::blank("ann", Role::Edit);
    let mut bob = Replica::blank("bob", Role::Edit);
    let c1 = ann.author(vec![cell(0, "A1", "1")]).expect("v1");
    bob.apply_remote(&c1).expect("v1");
    let c2 = ann.author(vec![cell(0, "A2", "2")]).expect("v2");
    let c3 = ann.author(vec![cell(0, "A3", "3")]).expect("v3");

    let applied = bob.reconnect(&[c2.clone(), c3.clone()]).expect("catch up");
    assert_eq!(applied.iter().map(|applied| applied.version).collect::<Vec<_>>(), vec![2, 3]);
    assert_eq!(bob.version(), 3);
    assert_eq!(bob.value(key(0), "A3"), Some(Value::Number(3.0)));

    let replay = bob.reconnect(&[c1, c2, c3]).expect("a replay is safe");
    assert!(replay.iter().all(|applied| applied.duplicate));
    assert_eq!(bob.version(), 3, "a replay never advances the version");
    assert_eq!(bob.value(key(0), "A1"), Some(Value::Number(1.0)));
}

#[test]
fn a_reconnect_stops_at_a_version_gap() {
    let mut ann = Replica::blank("ann", Role::Edit);
    let mut bob = Replica::blank("bob", Role::Edit);
    let c1 = ann.author(vec![cell(0, "A1", "1")]).expect("v1");
    bob.apply_remote(&c1).expect("v1");
    let _c2 = ann.author(vec![cell(0, "A2", "2")]).expect("v2 is lost");
    let c3 = ann.author(vec![cell(0, "A3", "3")]).expect("v3");

    assert_eq!(bob.reconnect(&[c3]), Err(ApplyError::VersionGap { current: 1, got: 3 }));
    assert_eq!(bob.version(), 1, "a gap leaves the replica where it was");
    assert_eq!(bob.value(key(0), "A3"), Some(Value::Empty));
}

#[test]
fn a_snapshot_and_its_tail_reach_the_same_document() {
    let mut ann = Replica::blank("ann", Role::Edit);
    let mut bob = Replica::blank("bob", Role::Edit);
    commit(&mut ann, &mut bob, vec![cell(0, "A1", "5")]);
    let snapshot = ann.commit().expect("the snapshot saves");
    let c2 = ann.author(vec![cell(0, "B1", "=A1*3")]).expect("v2");
    bob.apply_remote(&c2).expect("bob catches up before writing");
    let c3 = bob.author(vec![cell(0, "C1", "shared"), cell(0, "D1", "4")]).expect("v3");
    ann.apply_remote(&c3).expect("ann receives v3");

    let mut restored = Replica::from_commit("cat", Role::Edit, snapshot).expect("the snapshot opens");
    restored.reconnect(&[c2, c3]).expect("the tail applies");
    assert_eq!(restored.version(), 3);
    assert_eq!(restored.sheet_keys(), ann.sheet_keys());
    for (sheet, a1) in [(key(0), "A1"), (key(0), "B1"), (key(0), "C1"), (key(0), "D1")] {
        assert_eq!(restored.value(sheet, a1), ann.value(sheet, a1), "{a1}");
    }
}

#[test]
fn a_reconnect_keeps_the_replicas_own_history() {
    let mut ann = Replica::blank("ann", Role::Edit);
    let mut bob = Replica::blank("bob", Role::Edit);
    commit(&mut ann, &mut bob, vec![cell(0, "A1", "1")]);
    let own = bob.author(vec![cell(0, "B1", "2")]).expect("bob writes");
    ann.apply_remote(&own).expect("ann receives");
    let missed = ann.author(vec![cell(0, "C1", "3")]).expect("ann writes while bob is away");
    bob.reconnect(&[missed]).expect("bob catches up");

    let undo = bob.undo().expect("the local step survives the reconnect");
    assert_eq!(undo.origin, Origin::Undo);
    assert_eq!(bob.value(key(0), "B1"), Some(Value::Empty));
    assert_eq!(bob.value(key(0), "C1"), Some(Value::Number(3.0)));
}

// ---------------------------------------------------------------- increment 5: structural limits

fn chart(id: u32, cell: &str, mode: AnchorMode, width: f32, height: f32) -> Chart {
    Chart {
        id,
        kind: ChartKind::ColumnClustered,
        anchor: Anchor { cell: at(cell), dx: 0.0, dy: 0.0, width, height, mode },
        title: None,
        series: vec![Series { values: "Sheet1!$A$1:$A$5".into(), ..Default::default() }],
        legend: LegendPos::Bottom,
        data_labels: false,
        data_table: None,
        gridlines: true,
        style: 10,
        hole_size: 75,
        first_slice_angle: 0,
        x_title: None,
        y_title: None,
        source: Some("Sheet1!$A$1:$A$5".into()),
        by_rows: false,
        pivot: None,
    }
}

fn table() -> Table {
    let column = |name: &str| TableColumn {
        name: name.into(),
        totals: TotalsFn::None,
        totals_label: None,
        formula: None,
        unique_name: None,
        query_field_id: None,
        xml: None,
    };
    Table {
        id: 1,
        name: "Table1".into(),
        range: address("A1:C5"),
        header_row: true,
        totals_row: false,
        columns: vec![column("Alpha"), column("Beta"), column("Gamma")],
        style: "TableStyleMedium2".into(),
        banded_rows: true,
        banded_cols: false,
        first_col: false,
        last_col: false,
        filter_button: true,
        filter: vec![],
        table_type: None,
        connection_id: None,
        query_table: None,
    }
}

fn python_at(workbook: &mut Workbook, cell: &str, code: &str) {
    let sheet = workbook.sheet_mut(0).expect("a sheet");
    sheet.cells.set(at(cell), Cell { value: Value::Empty, formula: None, style: Default::default(), py: Some(Arc::new(PyCode::new(code))) });
}

fn chart_anchor(replica: &Replica, id: u32) -> Anchor {
    replica.workbook().sheet(0).and_then(|sheet| sheet.charts.iter().find(|chart| chart.id == id)).map(|chart| chart.anchor).expect("the chart")
}

#[test]
fn a_chart_follows_the_lines_it_is_pinned_to() {
    let mut workbook = Workbook::new();
    {
        let sheet = workbook.sheet_mut(0).expect("a sheet");
        sheet.charts.push(chart(1, "B4", AnchorMode::MoveAndSize, 120.0, 60.0));
        sheet.charts.push(chart(2, "C8", AnchorMode::MoveOnly, 120.0, 60.0));
        sheet.charts.push(chart(3, "D4", AnchorMode::Absolute, 120.0, 60.0));
    }
    let mut ann = Replica::new("ann", Role::Edit, workbook.clone());
    let mut bob = Replica::new("bob", Role::Edit, workbook);

    commit(&mut ann, &mut bob, vec![Op::InsertLines { sheet: key(0), axis: Axis::Rows, at: 1, count: 2 }]);

    for replica in [&ann, &bob] {
        let moved = chart_anchor(replica, 1);
        assert_eq!(moved.cell, at("B6"), "a two-cell anchor moves with its rows");
        assert_eq!((moved.width, moved.height), (120.0, 60.0), "and keeps its size when the grid below did not change");
        assert_eq!(chart_anchor(replica, 2).cell, at("C10"), "a one-cell anchor moves but does not size");
        assert_eq!(chart_anchor(replica, 3), chart_anchor(&ann, 3), "an absolute anchor stays put");
        assert_eq!(chart_anchor(replica, 3).cell, at("D4"));
    }
    // A chart's series move with the lines its data lives on.
    assert_eq!(ann.workbook().sheet(0).map(|sheet| sheet.charts[0].series[0].values.clone()), Some("Sheet1!$A$1:$A$7".into()));
    assert_eq!(bob.workbook().sheet(0).map(|sheet| sheet.charts[0].series[0].values.clone()), Some("Sheet1!$A$1:$A$7".into()));
}

#[test]
fn a_table_gains_a_column_when_columns_are_inserted_inside_it() {
    let mut workbook = Workbook::new();
    {
        let sheet = workbook.sheet_mut(0).expect("a sheet");
        sheet.tables.push(table());
        for (col, name) in ["Alpha", "Beta", "Gamma"].into_iter().enumerate() {
            sheet.cells.set(CellRef::new(0, col as u32), Cell::value(Value::text(name)));
        }
    }
    let mut ann = Replica::new("ann", Role::Edit, workbook.clone());
    let mut bob = Replica::new("bob", Role::Edit, workbook);

    commit(&mut ann, &mut bob, vec![Op::InsertLines { sheet: key(0), axis: Axis::Cols, at: 1, count: 1 }]);

    for replica in [&ann, &bob] {
        let table = &replica.workbook().sheet(0).expect("a sheet").tables[0];
        assert_eq!(table.range, address("A1:D5"), "the table widens with the inserted column");
        let names: Vec<&str> = table.columns.iter().map(|column| column.name.as_str()).collect();
        assert_eq!(names, vec!["Alpha", "Column4", "Beta", "Gamma"], "the new column is named like the app names it");
        assert_eq!(replica.value(key(0), "B1"), Some(Value::text("Column4")), "the new column's name is in its header cell");
        assert_eq!(replica.value(key(0), "C1"), Some(Value::text("Beta")), "the old headers moved with their columns");
        assert_eq!(replica.value(key(0), "D1"), Some(Value::text("Gamma")));
    }
}

#[test]
fn an_inserted_line_takes_the_format_of_the_line_before() {
    let mut workbook = Workbook::new();
    {
        let sheet = workbook.sheet_mut(0).expect("a sheet");
        let grouped = gridcraft_model::LineInfo { size: Some(40.0), custom: true, hidden: true, outline: 2, collapsed: true, ..Default::default() };
        sheet.rows.insert(0, grouped);
        sheet.cols.insert(0, gridcraft_model::LineInfo { size: Some(90.0), custom: true, ..Default::default() });
    }
    let mut ann = Replica::new("ann", Role::Edit, workbook.clone());
    let mut bob = Replica::new("bob", Role::Edit, workbook);

    commit(&mut ann, &mut bob, vec![Op::InsertLines { sheet: key(0), axis: Axis::Rows, at: 1, count: 1 }]);
    commit(&mut ann, &mut bob, vec![Op::InsertLines { sheet: key(0), axis: Axis::Cols, at: 1, count: 1 }]);

    for replica in [&ann, &bob] {
        let sheet = replica.workbook().sheet(0).expect("a sheet");
        let row = sheet.rows.get(&1).copied().expect("the inserted row carries a format");
        assert_eq!((row.size, row.custom), (Some(40.0), true), "the inserted row takes the size of the row above");
        assert_eq!((row.hidden, row.outline, row.collapsed), (false, 0, false), "but not its grouping");
        let col = sheet.cols.get(&1).copied().expect("the inserted column carries a format");
        assert_eq!((col.size, col.custom), (Some(90.0), true), "the inserted column takes the width of the column to its left");
    }
}

#[test]
fn a_pivot_table_follows_its_source_and_report_cells() {
    let mut workbook = Workbook::new();
    {
        let sheet = workbook.sheet_mut(0).expect("a sheet");
        sheet.pivots.push(PivotTable {
            id: 1,
            name: "PivotTable1".into(),
            source: "Sheet1!$A$1:$C$5".into(),
            anchor: at("E1"),
            last_range: Some(address("E1:G6")),
            ..Default::default()
        });
    }
    let mut ann = Replica::new("ann", Role::Edit, workbook.clone());
    let mut bob = Replica::new("bob", Role::Edit, workbook);

    commit(&mut ann, &mut bob, vec![Op::InsertLines { sheet: key(0), axis: Axis::Rows, at: 0, count: 2 }]);

    for replica in [&ann, &bob] {
        let pivot = &replica.workbook().sheet(0).expect("a sheet").pivots[0];
        assert_eq!(pivot.anchor, at("E3"), "the report moves with the rows above it");
        assert_eq!(pivot.last_range, Some(address("E3:G8")), "and so does the area it last wrote");
        assert_eq!(pivot.source, "Sheet1!$A$3:$C$7", "a range source grows with the inserted rows");
    }
}

#[test]
fn a_python_literal_is_rewritten_and_a_lost_reference_blocks_the_cell() {
    let mut workbook = Workbook::new();
    workbook.sheets.push(Arc::new(gridcraft_model::Sheet::new("Sheet2")));
    python_at(&mut workbook, "D1", "xl(\"A1:A4\")");
    python_at(&mut workbook, "E1", "xl(\"Sheet2!A1:A3\")");
    let mut ann = Replica::new("ann", Role::Edit, workbook.clone());
    let mut bob = Replica::new("bob", Role::Edit, workbook);

    commit(&mut ann, &mut bob, vec![Op::InsertLines { sheet: key(0), axis: Axis::Rows, at: 1, count: 1 }]);
    let code = |replica: &Replica, cell: &str| {
        replica.workbook().sheet(0).and_then(|sheet| sheet.cell(at(cell))).and_then(|cell| cell.py.as_ref()).map(|py| py.code.clone())
    };
    assert_eq!(code(&ann, "D1").as_deref(), Some("xl(\"A1:A5\")"), "the literal grows with the inserted row");
    assert_eq!(code(&bob, "D1").as_deref(), Some("xl(\"A1:A5\")"));
    assert_eq!(code(&ann, "E1").as_deref(), Some("xl(\"Sheet2!A1:A3\")"), "a reference on another sheet stays");

    // Deleting the sheet the literal reads leaves a stale result: the cell becomes new code.
    commit(&mut bob, &mut ann, vec![Op::DeleteSheet { sheet: key(1) }]);
    for replica in [&ann, &bob] {
        let blocked = replica.workbook().sheet(0).and_then(|sheet| sheet.cell(at("E1")));
        assert_eq!(blocked.map(|cell| cell.value.clone()), Some(Value::Error(CellError::Blocked)), "the cached result is stale and dropped");
        let text = code(replica, "E1").unwrap_or_default();
        assert!(text.contains("#REF!"), "the literal names the lost sheet: {text}");
        assert_eq!(code(replica, "D1").as_deref(), Some("xl(\"A1:A5\")"), "the literal on the living sheet is untouched");
    }
}

#[test]
fn a_python_rewrite_that_would_not_fit_refuses_the_whole_set() {
    // The largest code that still fits one cell, so that the one character the rewrite adds
    // ("A1:A9" becoming "A1:A10") is exactly what pushes it over the limit.
    let base = "xl(\"A1:A9\")";
    let mut filler = gridcraft_model::python::MAX_FORMULA_CHARS;
    while !PyCode::new(&format!("{base}{}", "#".repeat(filler))).fits() {
        filler -= 1;
    }
    let code = format!("{base}{}", "#".repeat(filler));
    let mut workbook = Workbook::new();
    python_at(&mut workbook, "C1", &code);
    let before = workbook.sheet(0).and_then(|sheet| sheet.cell(at("C1"))).and_then(|cell| cell.py.as_ref()).map(|py| py.code.clone());
    let mut ann = Replica::new("ann", Role::Edit, workbook);

    let refused = ann.author(vec![Op::InsertLines { sheet: key(0), axis: Axis::Rows, at: 5, count: 1 }]);
    assert!(matches!(refused, Err(EditError::Apply(ApplyError::Unsupported(_)))), "a rewrite that would overflow the cell refuses the set");
    assert_eq!(ann.version(), 0, "the document did not move");
    let after = ann.workbook().sheet(0).and_then(|sheet| sheet.cell(at("C1"))).and_then(|cell| cell.py.as_ref()).map(|py| py.code.clone());
    assert_eq!(after, before, "the code is unchanged, so nothing keeps a reference the edit moved");
}

#[test]
fn a_line_edit_moves_the_kept_vml_and_control_anchors() {
    let vml = concat!(
        "<xml xmlns:v=\"urn:schemas-microsoft-com:vml\" xmlns:o=\"urn:schemas-microsoft-com:office:office\" xmlns:x=\"urn:schemas-microsoft-com:office:excel\">",
        r#"<v:shape id="_x0000_s1025" style="position:absolute;margin-left:7.50pt;margin-top:60.00pt;width:96.00pt;height:80.00pt"><x:ClientData ObjectType="Checkbox"><x:Anchor>1, 0, 4, 0, 3, 0, 8, 0</x:Anchor></x:ClientData></v:shape>"#,
        r#"<v:shape id="_x0000_s1026" style="position:absolute;margin-left:7.50pt;margin-top:60.00pt;width:96.00pt;height:80.00pt"><x:ClientData ObjectType="Checkbox"><x:SizeWithCells/><x:Anchor>1, 0, 4, 0, 3, 0, 8, 0</x:Anchor></x:ClientData></v:shape>"#,
        r#"<v:shape id="_x0000_s1027" style="position:absolute;margin-left:7.50pt;margin-top:120.00pt;width:96.00pt;height:40.00pt"><x:ClientData ObjectType="Checkbox"><x:MoveWithCells/><x:SizeWithCells/><x:Anchor>1, 0, 7, 0, 3, 0, 9, 0</x:Anchor></x:ClientData></v:shape>"#,
        "</xml>",
    );
    let controls = concat!(
        "<controls xmlns:xdr=\"http://schemas.openxmlformats.org/drawingml/2006/spreadsheetDrawing\">",
        r#"<control shapeId="1325" r:id="rId5" name="Check Box 1"><controlPr><anchor moveWithCells="1" sizeWithCells="1"><from><xdr:col>1</xdr:col><xdr:colOff>0</xdr:colOff><xdr:row>7</xdr:row><xdr:rowOff>0</xdr:rowOff></from><to><xdr:col>3</xdr:col><xdr:colOff>0</xdr:colOff><xdr:row>9</xdr:row><xdr:rowOff>0</xdr:rowOff></to></anchor></controlPr></control>"#,
        "</controls>",
    );
    let mut workbook = Workbook::new();
    {
        let sheet = workbook.sheet_mut(0).expect("a sheet");
        sheet.preserved = Some(Arc::new(Preserved {
            vml: Some(PreservedPart {
                name: "xl/drawings/vmlDrawing1.vml".into(),
                content_type: "application/vnd.openxmlformats-officedocument.vmlDrawing".into(),
                data: vml.as_bytes().to_vec().into(),
                rels: vec![],
                dxfs: vec![],
                num_fmts: vec![],
            }),
            elements: vec![PreservedXml { slot: "controls".into(), xml: controls.into() }],
            ..Default::default()
        }));
    }
    let mut ann = Replica::new("ann", Role::Edit, workbook.clone());
    let mut bob = Replica::new("bob", Role::Edit, workbook);

    let change =
        ann.author(vec![Op::InsertLines { sheet: key(0), axis: Axis::Rows, at: 6, count: 1 }]).expect("a kept drawing no longer refuses a line edit");
    bob.apply_remote(&change).expect("the peer applies and moves its own kept anchors");

    for replica in [&ann, &bob] {
        let sheet = replica.workbook().sheet(0).expect("a sheet");
        let kept = sheet.preserved.as_ref().expect("the kept drawing stays");
        let text = std::str::from_utf8(&kept.vml.as_ref().expect("a VML drawing").data).expect("UTF-8");
        assert!(text.contains("<x:Anchor>1, 0, 4, 0, 3, 0, 9, 0</x:Anchor>"), "move-and-size grows with the inserted row");
        assert!(text.contains("<x:Anchor>1, 0, 4, 0, 3, 0, 8, 0</x:Anchor>"), "move-only keeps its size");
        assert!(text.contains("<x:Anchor>1, 0, 7, 0, 3, 0, 9, 0</x:Anchor>"), "an absolute anchor stays");
        let controls = &kept.elements[0].xml;
        assert!(controls.contains("<xdr:row>8</xdr:row>"), "the kept control's anchor moves with the row");
        assert!(controls.contains("<xdr:row>10</xdr:row>"));
    }

    let undo = ann.undo().expect("the image carries the kept parts, so the structural undo goes through");
    bob.apply_remote(&undo).expect("the peer applies the undo and puts its drawing back");

    for replica in [&ann, &bob] {
        let sheet = replica.workbook().sheet(0).expect("a sheet");
        let kept = sheet.preserved.as_ref().expect("the kept drawing stays");
        let text = std::str::from_utf8(&kept.vml.as_ref().expect("a VML drawing").data).expect("UTF-8");
        assert!(text.contains("<x:Anchor>1, 0, 4, 0, 3, 0, 8, 0</x:Anchor>"), "move-and-size is back to its pre-edit top row");
        assert!(!text.contains("<x:Anchor>1, 0, 4, 0, 3, 0, 9, 0</x:Anchor>"), "not at the anchor the insert moved it to");
        let controls = &kept.elements[0].xml;
        assert!(controls.contains("<xdr:row>7</xdr:row>"), "the kept control is back at its pre-edit row");
    }
    assert_eq!(ann.version(), 2, "the undo moved the document back");
}

/// A workbook whose one sheet keeps a sized checkbox at the VML anchor `anchor`, the shape the
/// `DocumentImage` carrier test moves.
fn kept_vml_workbook(anchor: &str) -> Workbook {
    let vml = format!(
        concat!(
            "<xml xmlns:v=\"urn:schemas-microsoft-com:vml\" xmlns:o=\"urn:schemas-microsoft-com:office:office\" xmlns:x=\"urn:schemas-microsoft-com:office:excel\">",
            r#"<v:shape id="_x0000_s1025" style="position:absolute;margin-left:7.50pt;margin-top:60.00pt;width:96.00pt;height:80.00pt"><x:ClientData ObjectType="Checkbox"><x:SizeWithCells/><x:Anchor>{}</x:Anchor></x:ClientData></v:shape>"#,
            "</xml>",
        ),
        anchor
    );
    let mut workbook = Workbook::new();
    {
        let sheet = workbook.sheet_mut(0).expect("a sheet");
        sheet.preserved = Some(Arc::new(Preserved {
            vml: Some(PreservedPart {
                name: "xl/drawings/vmlDrawing1.vml".into(),
                content_type: "application/vnd.openxmlformats-officedocument.vmlDrawing".into(),
                data: vml.into_bytes().into(),
                rels: vec![],
                dxfs: vec![],
                num_fmts: vec![],
            }),
            ..Default::default()
        }));
    }
    workbook
}

#[test]
fn a_structural_image_carries_the_kept_anchors_to_a_receiver() {
    // The image was recorded while the shape spanned rows 4..8.
    let source = kept_vml_workbook("1, 0, 4, 0, 3, 0, 8, 0");
    let sheet = source.sheet(0).expect("a sheet");
    let drawings = gridcraft_xlsx::snapshot_kept_drawings(sheet).expect("the kept anchors read");
    let parts = gridcraft_xlsx::snapshot_kept_parts(sheet);
    let image = DocumentImage { workbook: source, keys: vec![key(0)], version: 0, kept: vec![SheetKeptDrawings { key: key(0), drawings, parts }] };
    let set =
        ChangeSet { version: 1, actor: "ann".into(), origin: Origin::Undo, ops: vec![Op::RestoreStructure { image: Box::new(image) }], recalc: None };
    // The anchors travel through the wire form, not only the in-memory image.
    let wire = serde_json::to_string(&set).expect("an image serialises");
    let set: ChangeSet = serde_json::from_str(&wire).expect("and parses back");

    // The receiver's own read of the file sits at rows 4..9.
    let mut bob = Replica::new("bob", Role::Edit, kept_vml_workbook("1, 0, 4, 0, 3, 0, 9, 0"));
    bob.apply_remote(&set).expect("the image applies");

    let sheet = bob.workbook().sheet(0).expect("a sheet");
    let kept = sheet.preserved.as_ref().expect("the kept drawing stays");
    let text = std::str::from_utf8(&kept.vml.as_ref().expect("a VML drawing").data).expect("UTF-8");
    assert!(text.contains("<x:Anchor>1, 0, 4, 0, 3, 0, 8, 0</x:Anchor>"), "the receiver's kept part moves to the image's anchor");
    assert!(!text.contains("3, 0, 9, 0"), "and not the receiver's own stale anchor");
}

#[test]
fn a_structural_undo_recreates_a_kept_drawing_the_peer_never_held() {
    // ann holds a sized checkbox whose VML sits at rows 4..8; bob reached the same cells without
    // ever reading the sheet's kept drawing (a replica built from the change sets, not a commit).
    let mut ann = Replica::new("ann", Role::Edit, kept_vml_workbook("1, 0, 4, 0, 3, 0, 8, 0"));
    let mut bob = Replica::new("bob", Role::Edit, Workbook::new());
    let insert =
        ann.author(vec![Op::InsertLines { sheet: key(0), axis: Axis::Rows, at: 6, count: 1 }]).expect("a kept drawing no longer refuses a line edit");
    bob.apply_remote(&insert).expect("the peer applies the line edit");
    assert!(bob.workbook().sheet(0).and_then(|sheet| sheet.preserved.as_ref()).is_none(), "the peer began without the kept drawing");

    let undo = ann.undo().expect("the image carries the kept parts, so the structural undo goes through");
    // The keep drawing bytes travel through the wire form, not only the in-memory image.
    let wire = serde_json::to_string(&undo).expect("the undo set with its parts serialises");
    let undo: ChangeSet = serde_json::from_str(&wire).expect("and parses back");
    bob.apply_remote(&undo).expect("the peer recreates the drawing from the image");

    let sheet = bob.workbook().sheet(0).expect("a sheet");
    let kept = sheet.preserved.as_ref().expect("the undo recreated the kept drawing");
    let text = std::str::from_utf8(&kept.vml.as_ref().expect("a VML drawing").data).expect("UTF-8");
    assert!(text.contains("<x:Anchor>1, 0, 4, 0, 3, 0, 8, 0</x:Anchor>"), "the recreated drawing sits at the pre-edit anchor");
    assert_eq!(ann.version(), 2, "the author's undo moved the document back");
    assert_eq!(bob.version(), 2, "and the peer followed");
}

#[test]
fn a_structural_undo_keeps_the_receivers_kept_file_content() {
    let mut bob_workbook = Workbook::new();
    {
        let sheet = bob_workbook.sheet_mut(0).expect("a sheet");
        sheet.file_id = 7;
        sheet.preserved = Some(Arc::new(Preserved {
            elements: vec![gridcraft_model::PreservedXml { slot: "pageSetup".into(), xml: "rId1".into() }],
            ..Default::default()
        }));
    }
    let mut ann = Replica::blank("ann", Role::Edit);
    let mut bob = Replica::new("bob", Role::Edit, bob_workbook);
    commit(&mut ann, &mut bob, vec![cell(0, "A1", "1")]);
    commit(&mut ann, &mut bob, vec![Op::InsertLines { sheet: key(0), axis: Axis::Rows, at: 0, count: 1 }]);
    undo(&mut ann, &mut bob);

    let sheet = bob.workbook().sheet(0).expect("a sheet");
    assert_eq!(sheet.file_id, 7, "the sheet keeps its file id across a peer's structural undo");
    assert!(sheet.preserved.is_some(), "and the unmodelled parts this replica read from the file");
    assert_eq!(bob.value(key(0), "A1"), Some(Value::Number(1.0)), "the undo put the document back");
}

#[test]
fn a_structural_image_recorded_at_or_after_its_set_is_stale() {
    let mut ann = Replica::blank("ann", Role::Edit);
    let mut bob = Replica::blank("bob", Role::Edit);
    commit(&mut ann, &mut bob, vec![cell(0, "A1", "1")]);

    let forced = ChangeSet {
        version: 2,
        actor: "ann".into(),
        origin: Origin::Undo,
        ops: vec![Op::RestoreStructure {
            image: Box::new(DocumentImage { workbook: Workbook::new(), keys: vec![key(0)], version: 5, kept: Vec::new() }),
        }],
        recalc: None,
    };
    assert_eq!(bob.apply_remote(&forced), Err(ApplyError::Stale { image: 5, set: 2 }), "an image cannot be a state the set has not reached");
    assert_eq!(bob.version(), 1, "the document did not move");
    assert_eq!(bob.value(key(0), "A1"), Some(Value::Number(1.0)));
}

// ---------------------------------------------------------------- increment 8: convergence with tables

/// A table `A1:C5` with named headers, four data rows and a sum beside it, the shape a structural
/// edit has to keep consistent on every client.
fn table_workbook() -> Workbook {
    let mut workbook = Workbook::new();
    {
        let sheet = workbook.sheet_mut(0).expect("a sheet");
        sheet.tables.push(table());
        for (col, name) in ["Alpha", "Beta", "Gamma"].into_iter().enumerate() {
            sheet.cells.set(CellRef::new(0, col as u32), Cell::value(Value::text(name)));
        }
        for (offset, (a, b, c)) in [(10.0, 1.0, 100.0), (20.0, 2.0, 200.0), (30.0, 3.0, 300.0), (40.0, 4.0, 400.0)].into_iter().enumerate() {
            let row = offset as u32 + 1;
            sheet.cells.set(CellRef::new(row, 0), Cell::value(Value::Number(a)));
            sheet.cells.set(CellRef::new(row, 1), Cell::value(Value::Number(b)));
            sheet.cells.set(CellRef::new(row, 2), Cell::value(Value::Number(c)));
        }
        sheet.set_cell(
            at("E1"),
            Cell { value: Value::Empty, formula: Some(Arc::new(Formula::new("=SUM(A2:A5)"))), style: Default::default(), py: None },
        );
    }
    workbook
}

/// An in-process ordered session: the server seam the adapter leaves to the transport. One set is
/// authored on its replica and delivered to the rest, so every peer reads the same order and the
/// next author starts from the set before it.
struct Session {
    peers: Vec<Replica>,
}

impl Session {
    fn new<const N: usize>(actors: [&str; N], workbook: Workbook) -> Session {
        Session { peers: actors.into_iter().map(|actor| Replica::new(actor, Role::Edit, workbook.clone())).collect() }
    }

    fn index(&self, actor: &str) -> usize {
        self.peers.iter().position(|peer| peer.actor() == actor).expect("the actor is in the session")
    }

    fn author(&mut self, actor: &str, ops: Vec<Op>) -> ChangeSet {
        let index = self.index(actor);
        let change = self.peers[index].author(ops).expect("the author commits");
        for peer in self.peers.iter_mut().filter(|peer| peer.actor() != actor) {
            let applied = peer.apply_remote(&change).expect("the peer applies the ordered set");
            assert_eq!(applied.version, change.version);
        }
        change
    }

    fn peer_mut(&mut self, actor: &str) -> &mut Replica {
        let index = self.index(actor);
        &mut self.peers[index]
    }

    fn peers(&self) -> impl Iterator<Item = &Replica> {
        self.peers.iter()
    }

    fn assert_converged(&self) {
        let first = self.peers.first().expect("a session has a peer");
        for peer in self.peers.iter().skip(1) {
            assert_eq!(peer.version(), first.version(), "{} and {} hold one version", peer.actor(), first.actor());
            assert_eq!(peer.sheet_keys(), first.sheet_keys(), "{} and {} address the same sheets", peer.actor(), first.actor());
            assert_eq!(peer.workbook(), first.workbook(), "{} and {} converge", peer.actor(), first.actor());
        }
    }
}

#[test]
fn three_clients_insert_and_delete_table_lines_and_converge() {
    let mut session = Session::new(["ann", "bob", "cara"], table_workbook());
    session.author("ann", vec![Op::InsertLines { sheet: key(0), axis: Axis::Rows, at: 1, count: 1 }]);
    session.author("bob", vec![Op::InsertLines { sheet: key(0), axis: Axis::Cols, at: 1, count: 1 }]);
    session.author("cara", vec![Op::DeleteLines { sheet: key(0), axis: Axis::Rows, at: 1, count: 1 }]);

    session.assert_converged();
    for peer in session.peers() {
        let table = &peer.workbook().sheet(0).expect("a sheet").tables[0];
        assert_eq!(table.range, address("A1:D5"), "the inserted and deleted row cancel, the inserted column widens the table");
        let names: Vec<&str> = table.columns.iter().map(|column| column.name.as_str()).collect();
        assert_eq!(names, vec!["Alpha", "Column4", "Beta", "Gamma"]);
        assert_eq!(peer.value(key(0), "A1"), Some(Value::text("Alpha")));
        assert_eq!(peer.value(key(0), "B1"), Some(Value::text("Column4")), "the new column's name is in its header cell");
        assert_eq!(peer.value(key(0), "C1"), Some(Value::text("Beta")));
        assert_eq!(peer.value(key(0), "D1"), Some(Value::text("Gamma")));
        assert_eq!(peer.value(key(0), "A2"), Some(Value::Number(10.0)), "the first data row is where it started");
        assert_eq!(peer.value(key(0), "A5"), Some(Value::Number(40.0)));
        assert_eq!(peer.value(key(0), "F1"), Some(Value::Number(100.0)), "the sum follows the lines and still adds every data row");
    }
}

#[test]
fn three_clients_move_sheets_and_keep_a_table_and_its_references() {
    let mut session = Session::new(["ann", "bob", "cara"], table_workbook());
    let data = SheetKey(1);
    session.author("ann", vec![Op::AddSheet { key: data, name: "Data".into() }]);
    session.author("bob", vec![cell(1, "A1", "5"), cell(0, "G1", "=Data!A1")]);
    session.author("ann", vec![Op::MoveSheet { sheet: data, to: 0 }]);
    session.author("cara", vec![Op::MoveSheet { sheet: key(0), to: 1 }]);
    session.author("bob", vec![Op::MoveSheet { sheet: data, to: 1 }]);

    session.assert_converged();
    for peer in session.peers() {
        assert_eq!(peer.sheet_keys(), &[key(0), data][..], "the last move leaves Sheet1 first and Data second");
        assert_eq!(peer.sheet_name(key(0)), Some("Sheet1"));
        assert_eq!(peer.value(key(0), "G1"), Some(Value::Number(5.0)), "a move rewrites no reference");
        assert_eq!(peer.workbook().sheet(0).expect("a sheet").tables[0].range, address("A1:C5"), "the table rides with its sheet, not the key order");
        assert_eq!(peer.value(key(0), "A2"), Some(Value::Number(10.0)));
    }
}

#[test]
fn a_table_line_delete_wins_over_a_cell_write_and_blocks_its_undo() {
    let mut session = Session::new(["ann", "bob"], table_workbook());
    session.author("bob", vec![cell(0, "B3", "captured")]);
    session.author("ann", vec![Op::DeleteLines { sheet: key(0), axis: Axis::Rows, at: 2, count: 1 }]);

    session.assert_converged();
    for peer in session.peers() {
        assert_eq!(peer.value(key(0), "B3"), Some(Value::Number(3.0)), "the row below moved up and the captured text went with its row");
        assert_eq!(peer.workbook().sheet(0).expect("a sheet").tables[0].range, address("A1:C4"));
    }

    // A cell write lands after the delete, so ann's recorded image no longer describes the
    // document: her undo is refused instead of silently dropping bob's later write.
    session.author("bob", vec![cell(0, "A3", "after")]);
    assert_eq!(session.peer_mut("ann").undo(), Err(EditError::StructureChanged));
    session.assert_converged();
    for peer in session.peers() {
        assert_eq!(peer.value(key(0), "A3"), Some(Value::text("after")));
        assert_eq!(peer.value(key(0), "B3"), Some(Value::Number(3.0)));
    }
}

#[test]
fn a_later_structural_edit_clears_an_earlier_structural_undo() {
    let mut session = Session::new(["ann", "bob", "cara"], table_workbook());
    session.author("ann", vec![Op::InsertLines { sheet: key(0), axis: Axis::Cols, at: 2, count: 1 }]);
    session.author("bob", vec![Op::InsertLines { sheet: key(0), axis: Axis::Rows, at: 1, count: 1 }]);
    session.author("cara", vec![Op::DeleteLines { sheet: key(0), axis: Axis::Cols, at: 0, count: 1 }]);

    session.assert_converged();
    for peer in session.peers() {
        let table = &peer.workbook().sheet(0).expect("a sheet").tables[0];
        assert_eq!(table.range, address("A1:C6"), "the row insert widens the height, deleting the first column narrows the width");
        let names: Vec<&str> = table.columns.iter().map(|column| column.name.as_str()).collect();
        assert_eq!(names, vec!["Beta", "Column4", "Gamma"], "the deleted column leaves the table and the inserted one stays");
        assert_eq!(peer.value(key(0), "A1"), Some(Value::text("Beta")));
        assert_eq!(peer.value(key(0), "B1"), Some(Value::text("Column4")));
        assert_eq!(peer.value(key(0), "C1"), Some(Value::text("Gamma")));
        assert_eq!(peer.value(key(0), "A3"), Some(Value::Number(1.0)), "the second column's data moved into the deleted column's place");
        assert_eq!(peer.value(key(0), "C3"), Some(Value::Number(100.0)));
    }

    // cara's set changed the document's shape, so bob's recorded row image no longer describes
    // it: his structural undo would restore a table that no longer exists.
    assert_eq!(session.peer_mut("bob").undo(), Err(EditError::NothingToUndo));
}

// ---------------------------------------------------------------- increment 12: the shared contract and per-user history

use craft_live::{DocumentId, Frame, Join, JoinRequest, MockHub, Presence as _, Role as LiveRole, Scope, Sequence, Session as _};
use gridcraft_collab_adapter::{CHANGE_SCOPE, ContractError, EntryError, SubmitError};

#[test]
fn a_change_set_round_trips_through_the_contract_body() {
    use craft_live::Body;

    let change = ChangeSet { version: 1, actor: "ann".into(), origin: Origin::Edit, ops: vec![cell(0, "A1", "1")], recalc: None };
    let body = change.to_body().expect("the set encodes as an opaque command");
    assert_eq!(ChangeSet::from_body(&body).expect("the set decodes back"), change);

    let text = Body::Crdt { kind: "text".into(), payload: vec![0] };
    assert!(matches!(ChangeSet::from_body(&text), Err(ContractError::Body(_))), "a text body is not a change set");
    let foreign = Body::Frame(Frame::new(vec![0]));
    assert!(matches!(ChangeSet::from_body(&foreign), Err(ContractError::Body(_))), "a pass-through frame is not a change set");
}

#[test]
fn the_contract_sequences_change_sets_and_a_joiner_reads_the_tail() {
    let hub = MockHub::new();
    let doc = DocumentId::new("book");
    let scope = Scope::new(CHANGE_SCOPE);

    let ann =
        hub.join(&doc, &JoinRequest { display: "ann".into(), role: LiveRole::Edit, resume: Join::New }).expect("ann joins the contract session");
    let mut ann_replica = Replica::blank("ann", Role::Edit);
    let change = ann_replica.author(vec![cell(0, "A1", "1")]).expect("ann writes");
    let body = change.to_body().expect("encode");

    // The contract's rule: an ordered command needs its scope locked first.
    assert!(matches!(hub.submit(&doc, &ann.session, body.clone()), Err(craft_live::SessionError::LockRequired(_))));
    hub.acquire(&doc, &ann.session, &scope, 30_000).expect("ann locks the change scope");
    let sequence = hub.submit(&doc, &ann.session, body).expect("the relay accepts the set");
    assert_eq!(sequence, Sequence(1), "an acknowledgment is a durable position, not a local echo");

    // A peer that joins after the set receives it in the tail and converges.
    let bob =
        hub.join(&doc, &JoinRequest { display: "bob".into(), role: LiveRole::Edit, resume: Join::After(Sequence(0)) }).expect("bob joins after ann");
    assert_eq!(bob.tail.len(), 1, "bob's state was behind, so the relay hands him the one set he missed");
    let tail: Vec<ChangeSet> = bob.tail.iter().map(|entry| ChangeSet::from_body(&entry.body).expect("decode")).collect();
    let mut bob_replica = Replica::blank("bob", Role::Edit);
    bob_replica.reconnect(&tail).expect("bob applies the tail");
    assert_eq!(bob_replica.value(key(0), "A1"), Some(Value::Number(1.0)), "bob reads ann's write from the contract tail");
    assert_eq!(bob_replica.version(), change.version);
}

#[test]
fn a_lagging_submitter_gaps_and_the_relay_tail_closes_it() {
    let hub = MockHub::new();
    let doc = DocumentId::new("book");
    let join = |display: &str, resume: Join| {
        hub.join(&doc, &JoinRequest { display: display.into(), role: LiveRole::Edit, resume }).expect("the relay admits the session")
    };
    // Both clients join an empty room; only ann writes, so bob's replica stays at version 0.
    let bob = join("bob", Join::New);
    let ann = join("ann", Join::New);
    let mut ann_replica = Replica::blank("ann", Role::Edit);
    ann_replica.submit(&hub, &doc, &ann.session, "ann", vec![cell(0, "A1", "1")]).expect("ann's first set");
    ann_replica.submit(&hub, &doc, &ann.session, "ann", vec![cell(0, "B1", "2")]).expect("ann's second set");
    assert_eq!(ann_replica.version(), 2);

    // Bob writes before replaying: the relay sequences his set at the next position, not at the
    // local counter, so he learns the gap instead of inventing version 1.
    let mut bob_replica = Replica::blank("bob", Role::Edit);
    let gap = bob_replica
        .submit(&hub, &doc, &bob.session, "bob", vec![cell(0, "C1", "=A1+B1")])
        .expect_err("a lagging replica cannot name the relay's next position");
    assert_eq!(gap, SubmitError::Gap { current: 0, got: 3 }, "the version is the relay's");

    // The same order serves the missing tail, and it already contains bob's accepted set.
    let tail = join("bob", Join::After(Sequence(0))).tail;
    assert_eq!(tail.iter().map(|entry| entry.sequence.0).collect::<Vec<_>>(), vec![1, 2, 3]);
    let applied = bob_replica.apply_entries(&tail).expect("the tail closes the gap");
    assert!(applied.iter().all(|step| !step.duplicate), "each set lands once");
    assert_eq!(bob_replica.version(), 3);
    assert_eq!(bob_replica.value(key(0), "C1"), Some(Value::Number(3.0)), "bob's own formula is in the accepted set");

    // A replay of the same tail is a duplicate and never moves the version.
    let replay = bob_replica.apply_entries(&join("bob", Join::After(Sequence(0))).tail).expect("a replay is not a gap");
    assert!(replay.iter().all(|step| step.duplicate));
    assert_eq!(bob_replica.version(), 3);
}

#[test]
fn presence_round_trips_through_the_contract_opaque_payload() {
    let hub = MockHub::new();
    let doc = DocumentId::new("book");
    let ann =
        hub.join(&doc, &JoinRequest { display: "ann".into(), role: LiveRole::View, resume: Join::New }).expect("a viewer joins the contract session");
    let (kind, payload) = PresenceValue::Cursor(at("B2")).to_payload().expect("encode");
    assert_eq!(kind, presence_kind(PresenceKind::Cursor));
    hub.publish(&doc, &ann.session, &kind, payload).expect("a viewer may still publish presence");

    let snapshot = hub.snapshot(&doc).expect("the relay keeps the latest value");
    assert_eq!(snapshot.len(), 1);
    let entry = &snapshot[0];
    assert_eq!(entry.peer.display, "ann");
    assert_eq!(entry.peer.role, LiveRole::View, "presence is allowed without edit permission");
    assert_eq!(PresenceValue::from_payload(&entry.kind, &entry.payload), Some(PresenceValue::Cursor(at("B2"))));
    assert_eq!(
        PresenceValue::from_payload(presence_kind(PresenceKind::Selection), &entry.payload),
        None,
        "a cursor cannot cross into the selection kind"
    );
}

#[test]
fn per_user_history_undoes_only_the_requesting_users_step() {
    // One authoritative replica relays two users, as a session with per-user history does.
    let mut shared = Replica::blank("host", Role::Edit);
    let ann = shared.author_as("ann", vec![cell(0, "A1", "ann")]).expect("ann writes");
    let bob = shared.author_as("bob", vec![cell(0, "B1", "bob")]).expect("bob writes");
    assert_eq!(shared.value(key(0), "A1"), Some(Value::text("ann")));
    assert_eq!(shared.value(key(0), "B1"), Some(Value::text("bob")));

    let undo_bob = shared.undo_as("bob").expect("bob undoes his own step");
    assert_eq!(undo_bob.actor, "bob");
    assert_eq!(shared.value(key(0), "A1"), Some(Value::text("ann")), "ann's step survives bob's undo");
    assert_eq!(shared.value(key(0), "B1"), Some(Value::Empty), "bob's write is gone");

    let undo_ann = shared.undo_as("ann").expect("ann still has her own step");
    assert_eq!(undo_ann.actor, "ann");
    assert_eq!(shared.value(key(0), "A1"), Some(Value::Empty), "ann's write is gone");
    assert_eq!(shared.undo_as("ann"), Err(EditError::NothingToUndo), "ann's stack is empty");
    assert_eq!(shared.redo_as("bob").expect("bob can redo his step").actor, "bob");
    assert_eq!(shared.value(key(0), "B1"), Some(Value::text("bob")), "a redo puts bob's write back");
    assert_ne!(ann.version, bob.version, "the two sets are distinct ordered positions");
}

// ---------------------------------------------------------------- increment 13: the relay assigns the version

#[test]
fn the_relay_assigns_the_version_and_a_replay_does_not_move_it() {
    let hub = MockHub::new();
    let doc = DocumentId::new("book");
    let ann = hub.join(&doc, &JoinRequest { display: "ann".into(), role: LiveRole::Edit, resume: Join::New }).expect("ann joins the relay");
    let mut ann_replica = Replica::blank("ann", Role::Edit);

    let first = ann_replica.submit(&hub, &doc, &ann.session, "ann", vec![cell(0, "A1", "7")]).expect("the relay sequences ann's set");
    assert_eq!(first.version, 1, "the version is the relay's first sequence, not a local counter");
    assert_eq!(ann_replica.version(), 1, "the author applies the set at the relay's sequence");

    let bob =
        hub.join(&doc, &JoinRequest { display: "bob".into(), role: LiveRole::Edit, resume: Join::After(Sequence(0)) }).expect("bob joins after ann");
    let mut bob_replica = Replica::blank("bob", Role::Edit);
    let applied = bob_replica.apply_entries(&bob.tail).expect("bob applies the relay tail");
    assert_eq!(applied.len(), 1);
    assert!(!applied[0].duplicate);
    assert_eq!(bob_replica.version(), 1, "the entry's sequence is bob's version");
    assert_eq!(bob_replica.value(key(0), "A1"), Some(Value::Number(7.0)));

    // A replayed entry is a duplicate: the relay position it carries is already the held version.
    let replay = bob_replica.apply_entries(&bob.tail).expect("a replay is accepted");
    assert!(replay.iter().all(|applied| applied.duplicate));
    assert_eq!(bob_replica.version(), 1, "a replay never moves the version");

    let second = ann_replica.submit(&hub, &doc, &ann.session, "ann", vec![cell(0, "B1", "=A1*2")]).expect("ann submits again");
    assert_eq!(second.version, 2, "the relay assigns the next position");
    assert_eq!(ann_replica.version(), 2);
    assert_eq!(ann_replica.value(key(0), "B1"), Some(Value::Number(14.0)));
}

#[test]
fn two_clients_write_through_one_relay_sequence() {
    let hub = MockHub::new();
    let doc = DocumentId::new("book");
    let ann = hub.join(&doc, &JoinRequest { display: "ann".into(), role: LiveRole::Edit, resume: Join::New }).expect("ann joins the relay");
    let mut ann_replica = Replica::blank("ann", Role::Edit);
    ann_replica.submit(&hub, &doc, &ann.session, "ann", vec![cell(0, "A1", "3")]).expect("ann's first set");

    let bob =
        hub.join(&doc, &JoinRequest { display: "bob".into(), role: LiveRole::Edit, resume: Join::After(Sequence(0)) }).expect("bob joins after ann");
    let mut bob_replica = Replica::blank("bob", Role::Edit);
    bob_replica.apply_entries(&bob.tail).expect("bob catches up");
    let second = bob_replica.submit(&hub, &doc, &bob.session, "bob", vec![cell(0, "B1", "=A1+1")]).expect("bob's set is sequenced after ann's");
    assert_eq!(second.version, 2, "the relay orders both clients in one sequence");

    // ann reads bob's set from the relay, not from a locally invented version.
    let tail = hub
        .join(&doc, &JoinRequest { display: "ann-2".into(), role: LiveRole::Edit, resume: Join::After(Sequence(1)) })
        .expect("ann reads the tail after her own set");
    let applied = ann_replica.apply_entries(&tail.tail).expect("ann applies bob's entry");
    assert_eq!(applied.len(), 1);
    assert_eq!(applied[0].version, 2);
    assert_eq!(ann_replica.version(), 2);
    assert_eq!(ann_replica.value(key(0), "B1"), Some(Value::Number(4.0)));
    assert_eq!(bob_replica.value(key(0), "B1"), Some(Value::Number(4.0)));
}

#[test]
fn a_relay_sequence_gap_stops_and_a_snapshot_carries_the_version() {
    let hub = MockHub::new();
    let doc = DocumentId::new("book");
    let ann = hub.join(&doc, &JoinRequest { display: "ann".into(), role: LiveRole::Edit, resume: Join::New }).expect("ann joins the relay");
    let mut ann_replica = Replica::blank("ann", Role::Edit);
    ann_replica.submit(&hub, &doc, &ann.session, "ann", vec![cell(0, "A1", "1")]).expect("ann's first set");
    ann_replica.submit(&hub, &doc, &ann.session, "ann", vec![cell(0, "A2", "2")]).expect("ann's second set");

    let cara = hub
        .join(&doc, &JoinRequest { display: "cara".into(), role: LiveRole::Edit, resume: Join::After(Sequence(0)) })
        .expect("cara joins after ann");
    assert_eq!(cara.tail.len(), 2, "cara's state is behind, so the relay hands her both sets");

    let mut cara_replica = Replica::blank("cara", Role::Edit);
    assert_eq!(
        cara_replica.apply_entry(&cara.tail[1]),
        Err(EntryError::Apply(ApplyError::VersionGap { current: 0, got: 2 })),
        "skipping an entry is a gap, so the second entry does not apply"
    );
    assert_eq!(cara_replica.version(), 0, "a refused gap leaves the document untouched");
    cara_replica.apply_entries(&cara.tail).expect("the ordered tail applies");
    assert_eq!(cara_replica.version(), 2);

    let commit = ann_replica.commit().expect("a compacted snapshot");
    let fresh = Replica::from_commit("cara", Role::Edit, commit).expect("read the snapshot back");
    assert_eq!(fresh.version(), 2, "the snapshot carries the relay's version");
    assert_eq!(fresh.value(key(0), "A2"), Some(Value::Number(2.0)));
}

// ---------------------------------------------------------------- the `Texts` path: surface 4

#[test]
fn a_text_store_merges_character_operations_in_any_order() {
    use craft_live::{DocumentId, ReplicaId, Texts};
    use gridcraft_collab_adapter::{TextAddress, TextDraft, TextStore, cell_text_id, parse_text_id};

    let document = DocumentId::new("book");
    let text = cell_text_id(key(0), at("A1"));
    assert_eq!(parse_text_id(&text), Some(TextAddress::Cell { sheet: key(0), at: at("A1") }));

    let left = TextStore::new(document.clone());
    let right = TextStore::new(document.clone());
    left.create(&document, &text).expect("the left text exists");
    right.create(&document, &text).expect("the right text exists");

    let mut first = TextDraft::new(text.clone(), ReplicaId(1));
    let mut second = TextDraft::new(text.clone(), ReplicaId(2));
    let first_ops = first.append("abc");
    let second_ops = second.append("XY");
    for op in first_ops.iter().chain(second_ops.iter()) {
        left.apply(&document, &text, op).expect("the left store merges");
    }
    for op in second_ops.iter().rev().chain(first_ops.iter().rev()) {
        right.apply(&document, &text, op).expect("the right store merges");
    }
    assert_eq!(left.text(&document, &text), right.text(&document, &text), "the engine merges in any order");
    let converged = left.text(&document, &text).expect("the text reads");

    // A replay of the same operations changes nothing: the engine de-duplicates by element id.
    for op in first_ops.iter().chain(second_ops.iter()) {
        left.apply(&document, &text, op).expect("a replay is accepted");
    }
    assert_eq!(left.text(&document, &text), Ok(converged), "a repeat does not duplicate a character");
}

#[test]
fn a_resolved_text_writes_a_cell_and_a_range_outside_the_journal() {
    let mut replica = Replica::blank("ann", Role::Edit);
    replica.apply_cell_text(key(0), "A1", "=1+2").expect("the resolved formula writes the cell");
    assert_eq!(replica.value(key(0), "A1"), Some(Value::Number(3.0)), "the formula recalculates");
    assert_eq!(replica.input_text(key(0), "A1"), Some("=1+2".to_owned()), "the formula text reads back");
    assert_eq!(replica.version(), 0, "a text write moves no version");

    replica.apply_range_text(key(0), "B1:C2", "x\ty\n1\t2").expect("the resolved block writes the range");
    assert_eq!(replica.value(key(0), "B1"), Some(Value::text("x")));
    assert_eq!(replica.value(key(0), "C2"), Some(Value::Number(2.0)));
    assert_eq!(replica.range_input_text(key(0), "B1:C2"), Some("x\ty\n1\t2".to_owned()));
    assert_eq!(replica.version(), 0, "the block write moves no version either");
}

#[test]
fn a_formula_bar_replacement_tombstones_only_the_drafts_run_and_converges() {
    use craft_live::{DocumentId, ReplicaId, Texts};
    use gridcraft_collab_adapter::{TextDraft, TextStore, cell_text_id};

    let document = DocumentId::new("book");
    let text = cell_text_id(key(0), at("A1"));
    let left = TextStore::new(document.clone());
    let right = TextStore::new(document.clone());
    left.create(&document, &text).expect("the left text exists");
    right.create(&document, &text).expect("the right text exists");

    let mut ann = TextDraft::new(text.clone(), ReplicaId(1));
    let mut bob = TextDraft::new(text.clone(), ReplicaId(2));
    // Ann enters `hel`, then re-enters the cell as `hello`: the entry replaces the run she wrote,
    // as the formula bar's second commit does. Bob types into the same cell concurrently.
    let first = ann.append("hel");
    let reentry = ann.replace("hello");
    let peer = bob.append("lo");

    for op in first.iter().chain(reentry.iter()).chain(peer.iter()) {
        left.apply(&document, &text, op).expect("the left store merges");
    }
    for op in peer.iter().rev().chain(reentry.iter().rev()).chain(first.iter().rev()) {
        right.apply(&document, &text, op).expect("the right store merges");
    }
    let merged = left.text(&document, &text).expect("the text reads");
    assert_eq!(right.text(&document, &text), Ok(merged.clone()), "the engine merges in any order");
    assert!(!merged.contains("helhello"), "the re-entry replaced ann's first run, it did not append: {merged}");
    assert!(merged.contains("hello") && merged.contains("lo"), "both runs survive: {merged}");

    // A relay-resolved replay changes nothing.
    for op in first.iter().chain(reentry.iter()).chain(peer.iter()) {
        left.apply(&document, &text, op).expect("a replay is accepted");
    }
    assert_eq!(left.text(&document, &text), Ok(merged.clone()), "a repeat does not duplicate a character");

    // Mirroring the resolved string writes the cell outside the journal and moves no version.
    let mut replica = Replica::blank("ann", Role::Edit);
    replica.apply_cell_text(key(0), "A1", &merged).expect("the resolved entry mirrors into the replica");
    assert_eq!(replica.input_text(key(0), "A1"), Some(merged));
    assert_eq!(replica.version(), 0, "a formula-bar text entry moves no version");
}

#[test]
fn concurrent_inserts_inside_a_deleted_run_and_a_range_block_survive_the_shared_engine() {
    use craft_live::{DocumentId, ElementId, ReplicaId, TextOp, Texts};
    use gridcraft_collab_adapter::{TextDraft, TextStore, cell_text_id, range_text_id};

    let document = DocumentId::new("book");
    let cell = cell_text_id(key(0), at("A1"));
    let range = range_text_id(key(0), address("B1:C2"));
    let left = TextStore::new(document.clone());
    let right = TextStore::new(document.clone());
    for text in [&cell, &range] {
        left.create(&document, text).expect("the left text exists");
        right.create(&document, text).expect("the right text exists");
    }

    // Ann enters `hello` in the cell and a two-cell block in the range; bob inserts one character
    // inside each run — after ann's second character — before ann re-enters both.
    let mut ann_cell = TextDraft::new(cell.clone(), ReplicaId(1));
    let mut ann_range = TextDraft::new(range.clone(), ReplicaId(1));
    let cell_run = ann_cell.append("hello");
    let range_run = ann_range.append("x\ty");
    let cell_ids: Vec<ElementId> = cell_run
        .iter()
        .filter_map(|op| match op {
            TextOp::Insert { id, .. } => Some(*id),
            TextOp::Delete { .. } => None,
        })
        .collect();
    let range_ids: Vec<ElementId> = range_run
        .iter()
        .filter_map(|op| match op {
            TextOp::Insert { id, .. } => Some(*id),
            TextOp::Delete { .. } => None,
        })
        .collect();
    let inside_cell = TextOp::Insert { id: ElementId { replica: ReplicaId(2), counter: 0 }, after: Some(cell_ids[1]), text: 'X' };
    let inside_range = TextOp::Insert { id: ElementId { replica: ReplicaId(2), counter: 1 }, after: Some(range_ids[0]), text: '!' };
    let cell_replace = ann_cell.replace("bye");
    let range_replace = ann_range.replace("p\tq");
    assert_eq!(
        cell_replace.iter().filter(|op| matches!(op, TextOp::Delete { .. })).count(),
        5,
        "the re-entry tombstones exactly ann's five characters"
    );
    assert_eq!(range_replace.iter().filter(|op| matches!(op, TextOp::Delete { .. })).count(), 3, "and exactly the block's three");

    let ops: Vec<(&craft_live::TextId, TextOp)> = cell_run
        .iter()
        .chain(std::iter::once(&inside_cell))
        .chain(cell_replace.iter())
        .map(|op| (&cell, *op))
        .chain(range_run.iter().chain(std::iter::once(&inside_range)).chain(range_replace.iter()).map(|op| (&range, *op)))
        .collect();
    for (text, op) in &ops {
        left.apply(&document, text, op).expect("the left store merges");
    }
    for (text, op) in ops.iter().rev() {
        right.apply(&document, text, op).expect("the right store merges");
    }

    let cell_text = left.text(&document, &cell).expect("the cell text reads");
    let range_text = left.text(&document, &range).expect("the range text reads");
    assert_eq!(right.text(&document, &cell), Ok(cell_text.clone()), "the shared engine converges in any order");
    assert_eq!(right.text(&document, &range), Ok(range_text.clone()), "the block converges too");
    assert!(cell_text.contains("bye") && cell_text.contains('X'), "the re-entry replaced ann's run and bob's insert survived: {cell_text}");
    assert!(!cell_text.contains("hello"), "ann's first run is gone: {cell_text}");
    assert!(
        range_text.contains('p') && range_text.contains('q') && range_text.contains('!'),
        "the block re-entry and bob's insert both stand: {range_text:?}"
    );
    assert!(!range_text.contains('x'), "the old block is tombstoned: {range_text:?}");

    // A replayed replacement changes nothing: the engine de-duplicates by element id.
    for (text, replace) in [(&cell, &cell_replace), (&range, &range_replace)] {
        for op in replace {
            left.apply(&document, text, op).expect("a replay is accepted");
        }
    }
    assert_eq!(left.text(&document, &cell), Ok(cell_text), "a repeat does not duplicate a character");
    assert_eq!(left.text(&document, &range), Ok(range_text), "nor does it duplicate a block character");

    // The resolved strings mirror into a replica outside the journal and move no version.
    let mut replica = Replica::blank("ann", Role::Edit);
    replica.apply_cell_text(key(0), "A1", &left.text(&document, &cell).expect("the cell reads")).expect("the cell mirrors");
    replica.apply_range_text(key(0), "B1:C2", &left.text(&document, &range).expect("the range reads")).expect("the block mirrors");
    assert_eq!(replica.version(), 0, "both text entries stay outside the ordered journal");
}

/// A document that arrived without a calculation is calculated once, and every later content set
/// recalculates its own group through the graph kept beside the document.
///
/// The chain `A1 → B1 → C1` and an array anchored at `E1` reading `B1` cover both edges of that
/// path: the dependents of a written cell and the spill of a formula the write unblocks. The value
/// every replica must agree on is the one a whole-workbook recalculation gives, and the `.xlsx`
/// commit — which recalculates on the way in — is the third opinion on it.
#[test]
fn a_warm_content_set_recalculates_its_own_group_and_the_commit_agrees() {
    let mut workbook = Workbook::new();
    {
        let sheet = workbook.sheet_mut(0).expect("a sheet");
        sheet.cells.set(at("A1"), Cell::value(Value::Number(1.0)));
        sheet.set_cell(at("B1"), Cell { value: Value::Empty, formula: Some(Arc::new(Formula::new("=A1*2"))), ..Default::default() });
        sheet.set_cell(at("C1"), Cell { value: Value::Empty, formula: Some(Arc::new(Formula::new("=B1+1"))), ..Default::default() });
        sheet.set_cell(at("E1"), Cell { value: Value::Empty, formula: Some(Arc::new(Formula::new("=SEQUENCE(3,1,B1,1)"))), ..Default::default() });
    }
    // Neither replica was calculated before the first set: that set owes the whole workbook.
    let mut ann = Replica::new("ann", Role::Edit, workbook.clone());
    let mut bob = Replica::new("bob", Role::Edit, workbook);

    let check = |replica: &Replica, label: &str| {
        let a1 = match replica.value(key(0), "A1") {
            Some(Value::Number(n)) => n,
            other => panic!("{label}: A1 read as {other:?}"),
        };
        assert_eq!(replica.value(key(0), "B1"), Some(Value::Number(a1 * 2.0)), "{label}: the dependent follows");
        assert_eq!(replica.value(key(0), "C1"), Some(Value::Number(a1 * 2.0 + 1.0)), "{label}: the second link follows");
        for (step, at) in ["E1", "E2", "E3"].iter().enumerate() {
            let want = Value::Number(a1 * 2.0 + step as f64);
            assert_eq!(replica.value(key(0), at), Some(want), "{label}: the array spills {at}");
        }
    };

    // The first set builds the graph and evaluates the workbook; the rest ride it.
    for step in 0..20u32 {
        commit(&mut ann, &mut bob, vec![cell(0, "A1", &(10 + step).to_string())]);
        check(&ann, "the author");
        check(&bob, "the peer");
    }

    // A structural set still moves everything and stays correct on both replicas.
    commit(&mut ann, &mut bob, vec![Op::InsertLines { sheet: key(0), axis: Axis::Rows, at: 0, count: 1 }]);
    commit(&mut ann, &mut bob, vec![cell(0, "A2", "7")]);
    assert_eq!(ann.value(key(0), "B2"), Some(Value::Number(14.0)), "the shifted formula reads the new input");
    assert_eq!(bob.value(key(0), "B2"), Some(Value::Number(14.0)));
    assert_eq!(ann.value(key(0), "E4"), Some(Value::Number(16.0)), "the shifted anchor spills from its new row");

    // The commit recalculates from scratch on the way in; it must hold the same document.
    let commit = ann.commit().expect("the room commits");
    let cat = Replica::from_commit("cat", Role::Edit, commit).expect("the commit opens");
    for a1 in ["A1", "A2", "B2", "C2", "E2", "E3", "E4"] {
        assert_eq!(cat.value(key(0), a1), ann.value(key(0), a1), "{a1} survives the commit");
        assert_eq!(cat.value(key(0), a1), bob.value(key(0), a1), "{a1} is the same on the peer");
    }
}

/// Every cell of a document as a replica holds it: the whole grid of four sheets, so a stale value
/// anywhere is compared, not only the cells the test names.
fn grid(replica: &Replica) -> Vec<Option<Value>> {
    let mut out = Vec::new();
    for sheet in 0..4u64 {
        for row in 0..20u32 {
            for col in 0..10u32 {
                let at = CellRef::new(row, col).a1();
                out.push(replica.value(key(sheet), &at));
            }
        }
    }
    out
}

/// Every formula on a replica's sheets, as `(sheet, cell, text)`, with the text checked against
/// the tree it came from: a structural set leaves a moved formula's text pending, so reading it
/// here is where the deferred print is compared with the tree, the peer and the commit.
fn formulas(replica: &Replica) -> Vec<(usize, CellRef, String)> {
    let mut out = Vec::new();
    for (index, sheet) in replica.workbook().sheets.iter().enumerate() {
        for (at, cell) in sheet.cells.iter() {
            let Some(formula) = &cell.formula else { continue };
            let text = formula.with_expr(gridcraft_formula::print).unwrap_or_else(|| formula.text.to_string());
            assert_eq!(formula.text.as_str(), text, "sheet {index} {at:?}: the text matches the tree it came from");
            out.push((index, at, text));
        }
    }
    out
}

/// The `.xlsx` commit — which recalculates on the way in — opened afresh: it must hold the same
/// document as both replicas, formulas included, so a deferred print and the peer agree with a
/// whole recalculation and with the file.
fn assert_commit_agrees(ann: &Replica, bob: &Replica, what: &str) {
    let opened = Replica::from_commit("cat", Role::Edit, ann.commit().expect("the room commits")).expect("the commit opens");
    assert_eq!(grid(ann), grid(&opened), "{what}: matches a whole recalculation");
    assert_eq!(grid(bob), grid(&opened), "{what}: and the peer too");
    assert_eq!(formulas(ann), formulas(bob), "{what}: both replicas hold the same formula text");
    assert_eq!(formulas(ann), formulas(&opened), "{what}: and the commit agrees");
}

/// A structural set follows the graph instead of rebuilding it, and what it leaves agrees with a
/// whole recalculation.
///
/// The sheets hold every shape the line mapping has to get right: a reference below the edit, an
/// absolute one, a total spanning the insertion point, a range whose height a formula reads, a
/// reference a deletion turns into `#REF!`, an array formula that goes with its row, a dynamic
/// reference whose text no rewrite touches, and references from another sheet. Each set is checked
/// on both replicas, and the `.xlsx` commit — which recalculates on the way in — is the third
/// opinion on all 800 cells.
#[test]
fn a_structural_set_follows_the_graph_and_the_commit_agrees() {
    let mut workbook = Workbook::new();
    {
        let data = workbook.sheet_mut(0).expect("a sheet");
        data.name = "Data".into();
        for row in 1..=11u32 {
            data.cells.set(CellRef::new(row, 0), Cell::value(Value::Number(f64::from(row * 10))));
        }
        let at = |a1: &str| CellRef::parse(a1).expect("a cell");
        let formula = |sheet: &mut gridcraft_model::Sheet, a1: &str, text: &str| {
            sheet.set_cell(at(a1), Cell { value: Value::Empty, formula: Some(Arc::new(Formula::new(text))), ..Default::default() });
        };
        formula(data, "B1", "=SUM($A$2:$A$12)");
        formula(data, "B2", "=ROWS($A$2:$A$12)");
        formula(data, "C1", "=A6*2");
        formula(data, "C2", "=$A$6");
        formula(data, "D1", "=INDIRECT(\"Data!A7\")");
        formula(data, "E1", "=A1+1");
        formula(data, "F1", "=A4");
        formula(data, "H2", "=Extra!A1");
        // A formula inside the block a later deletion removes.
        formula(data, "A4", "=A2*10");
    }
    workbook.sheets.push(Arc::new(gridcraft_model::Sheet::new("Totals")));
    {
        let totals = workbook.sheet_mut(1).expect("a sheet");
        let at = |a1: &str| CellRef::parse(a1).expect("a cell");
        for (a1, text) in [("A1", "=Data!A6"), ("A2", "=SUM(Data!A2:A12)"), ("A3", "=Data!A4")] {
            totals.set_cell(at(a1), Cell { value: Value::Empty, formula: Some(Arc::new(Formula::new(text))), ..Default::default() });
        }
    }
    let mut ann = Replica::new("ann", Role::Edit, workbook.clone());
    let mut bob = Replica::new("bob", Role::Edit, workbook);

    // The first set calculates the document once; every later set rides the graph.
    commit(&mut ann, &mut bob, vec![cell(0, "A1", "5")]);
    let total = |replica: &Replica| match replica.value(key(0), "B1") {
        Some(Value::Number(n)) => n,
        other => panic!("the total read as {other:?}"),
    };

    // Two rows inserted over the block: the total spans them, the height follows them, and the
    // references below move with their data.
    commit(&mut ann, &mut bob, vec![Op::InsertLines { sheet: key(0), axis: Axis::Rows, at: 5, count: 2 }]);
    assert_eq!(ann.value(key(0), "B2"), Some(Value::Number(13.0)), "the range spans the insertion");
    assert_eq!(bob.value(key(0), "B2"), Some(Value::Number(13.0)));
    assert_eq!(ann.value(key(0), "C1"), Some(Value::Number(100.0)), "=A6*2 moved with its input to A8");
    assert_eq!(bob.value(key(0), "C1"), Some(Value::Number(100.0)));
    assert_eq!(ann.value(key(0), "D1"), Some(Value::Number(0.0)), "INDIRECT keeps A7, which the insertion left blank");
    assert_eq!(bob.value(key(0), "D1"), Some(Value::Number(0.0)));
    assert_eq!(total(&ann), total(&bob));

    // The commit recalculates from scratch: it must hold the same document, formulas included.
    assert_commit_agrees(&ann, &bob, "the insert");

    // Two rows deleted from the block: the reference inside it is `#REF!`, the total shrinks, and
    // the array formula in the block goes with its row.
    commit(&mut ann, &mut bob, vec![Op::DeleteLines { sheet: key(0), axis: Axis::Rows, at: 3, count: 2 }]);
    assert_eq!(ann.value(key(0), "F1"), Some(Value::Error(CellError::Ref)), "=A4 lost its cell");
    assert_eq!(bob.value(key(0), "F1"), Some(Value::Error(CellError::Ref)));
    assert_eq!(ann.value(key(0), "B2"), Some(Value::Number(11.0)), "the range lost the deleted rows");
    assert_commit_agrees(&ann, &bob, "the delete");

    // A column inserted shifts the formulas sideways; their values stay where they were.
    commit(&mut ann, &mut bob, vec![Op::InsertLines { sheet: key(0), axis: Axis::Cols, at: 1, count: 1 }]);
    assert_eq!(ann.value(key(0), "C2"), Some(Value::Number(11.0)), "=ROWS moved to C2");
    assert_commit_agrees(&ann, &bob, "the column insert");

    // A sheet that did not exist resolves now: `=Extra!A1` was `#REF!` and is 7 once `Extra` is
    // there with a value in it.
    commit(&mut ann, &mut bob, vec![Op::AddSheet { key: key(2), name: "Extra".into() }]);
    commit(&mut ann, &mut bob, vec![cell(2, "A1", "7")]);
    assert_eq!(ann.value(key(0), "I2"), Some(Value::Number(7.0)), "the reference resolves once the sheet exists");
    assert_eq!(bob.value(key(0), "I2"), Some(Value::Number(7.0)));
    commit(&mut ann, &mut bob, vec![cell(0, "J4", "=Extra!A1*2")]);
    assert_eq!(ann.value(key(0), "J4"), Some(Value::Number(14.0)));

    // A sheet moved to the front re-indexes the others; nothing a formula reads changes.
    commit(&mut ann, &mut bob, vec![Op::AddSheet { key: key(3), name: "Third".into() }]);
    commit(&mut ann, &mut bob, vec![cell(3, "A1", "3")]);
    commit(&mut ann, &mut bob, vec![Op::MoveSheet { sheet: key(3), to: 0 }]);
    assert_eq!(ann.value(key(0), "I2"), Some(Value::Number(7.0)), "a move changes no value");
    assert_eq!(bob.value(key(0), "I2"), Some(Value::Number(7.0)));

    // A rename rewrites the references by name; they resolve to the same cells.
    commit(&mut ann, &mut bob, vec![Op::RenameSheet { sheet: key(1), name: "Summary".into() }]);
    assert_eq!(ann.value(key(1), "A1"), bob.value(key(1), "A1"), "the rename moves no value");

    // Deleting a sheet turns every reference to it into `#REF!`.
    commit(&mut ann, &mut bob, vec![Op::DeleteSheet { sheet: key(2) }]);
    assert_eq!(ann.value(key(0), "J4"), Some(Value::Error(CellError::Ref)), "the deleted sheet's reader lost it");
    assert_eq!(bob.value(key(0), "J4"), Some(Value::Error(CellError::Ref)));

    assert_commit_agrees(&ann, &bob, "every set so far");
    assert_eq!(ann.value(key(0), "A1"), bob.value(key(0), "A1"));
}

/// TASK §8: two or three clients edit different cells of one book at once and all read the same
/// values. The ordered session delivers each set to the others before the next author writes.
#[test]
fn three_clients_edit_different_cells_and_converge() {
    let mut session = Session::new(["ann", "bob", "cara"], Workbook::new());
    session.author("ann", vec![cell(0, "A1", "1")]);
    session.author("bob", vec![cell(0, "B2", "=A1*2")]);
    session.author("cara", vec![cell(0, "C3", "=SUM(A1:B2)")]);

    session.assert_converged();
    for peer in session.peers() {
        assert_eq!(peer.version(), 3);
        assert_eq!(peer.value(key(0), "A1"), Some(Value::Number(1.0)), "{} reads ann's cell", peer.actor());
        assert_eq!(peer.value(key(0), "B2"), Some(Value::Number(2.0)), "{} reads bob's formula", peer.actor());
        assert_eq!(peer.value(key(0), "C3"), Some(Value::Number(3.0)), "{} reads cara's formula over both", peer.actor());
    }
}

/// TASK §2: two users change the same cell. The ordered last write wins on every replica, and the
/// earlier writer's undo is refused rather than silently dropping the peer's later value.
#[test]
fn two_editors_writing_one_cell_keep_the_ordered_last_write() {
    let mut session = Session::new(["ann", "bob"], Workbook::new());
    session.author("ann", vec![cell(0, "A1", "1")]);
    session.author("bob", vec![cell(0, "A1", "2")]);
    session.author("ann", vec![cell(0, "A1", "3")]);

    session.assert_converged();
    for peer in session.peers() {
        assert_eq!(peer.value(key(0), "A1"), Some(Value::Number(3.0)), "the ordered last write wins for {}", peer.actor());
    }
    assert_eq!(session.peer_mut("bob").undo(), Err(EditError::CellChanged { sheet: key(0), at: at("A1") }), "bob cannot undo over ann's later write");
}

/// Volatile formulas read the host clock and RNG. The ordered set carries the stamp of its
/// recalculation, so the author, the relay and every peer draw the same values for them and for
/// everything reading them; a commit and a snapshot keep those values instead of drawing again.
#[test]
fn volatile_formula_results_travel_with_the_ordered_set() {
    let mut ann = Replica::blank("ann", Role::Edit);
    let mut bob = Replica::blank("bob", Role::Edit);

    commit(
        &mut ann,
        &mut bob,
        vec![
            cell(0, "A1", "=NOW()"),
            cell(0, "B1", "=RAND()"),
            cell(0, "C1", "=RANDBETWEEN(1,1000)"),
            cell(0, "D1", "=RANDARRAY(2,2)"),
            cell(0, "F1", "=B1*2"),
        ],
    );
    for at in ["A1", "B1", "C1", "D1", "E1", "D2", "E2", "F1"] {
        let left = ann.value(key(0), at);
        assert_ne!(left, Some(Value::Empty), "ann computed {at}");
        assert_eq!(left, bob.value(key(0), at), "the peer agrees on volatile {at}");
    }
    let (now, rand, between) = (ann.value(key(0), "A1"), ann.value(key(0), "B1"), ann.value(key(0), "C1"));
    assert!(matches!(now, Some(Value::Number(n)) if n > 40_000.0), "NOW is a date serial: {now:?}");
    assert!(matches!(rand, Some(Value::Number(n)) if (0.0..1.0).contains(&n)), "RAND is in [0,1): {rand:?}");
    assert!(matches!(between, Some(Value::Number(n)) if n.fract() == 0.0 && (1.0..=1000.0).contains(&n)), "RANDBETWEEN: {between:?}");
    let number = |value: Option<Value>| match value {
        Some(Value::Number(n)) => n,
        _ => f64::NAN,
    };
    assert_eq!(number(ann.value(key(0), "F1")), number(ann.value(key(0), "B1")) * 2.0, "the dependent uses the shared random value");

    // A replica opened from the commit has the same document but a different calculation
    // generator history; the next set's stamp still lands both on the same values.
    let opened = ann.commit().expect("ann commits");
    let mut synced = Replica::from_commit("synced", Role::Edit, opened).expect("a peer opens the commit");
    // Scalar volatile caches keep their committed value; the `.xlsx` reader drops cached spill
    // cells, so a volatile spill anchor lays its spill out again from the commit's version stamp.
    for at in ["A1", "B1", "C1", "F1"] {
        assert_eq!(synced.value(key(0), at), ann.value(key(0), at), "the commit keeps volatile {at}");
    }
    for at in ["D1", "E1", "D2", "E2"] {
        assert!(matches!(synced.value(key(0), at), Some(Value::Number(_))), "the commit spills a value at {at}");
    }
    let change = ann.author(vec![cell(0, "G1", "=RAND()")]).expect("ann authors the next set");
    bob.apply_remote(&change).expect("bob applies");
    synced.apply_remote(&change).expect("the opened peer applies");
    assert_eq!(ann.value(key(0), "G1"), bob.value(key(0), "G1"));
    assert_eq!(ann.value(key(0), "G1"), synced.value(key(0), "G1"));
    assert_ne!(ann.value(key(0), "G1"), rand, "a new set draws a fresh value");
    for at in ["A1", "B1", "C1", "D1", "E1", "D2", "E2", "F1"] {
        assert_eq!(ann.value(key(0), at), bob.value(key(0), at), "the earlier volatile cell stays convergent at {at}");
        assert_eq!(ann.value(key(0), at), synced.value(key(0), at), "the opened peer keeps the earlier volatile {at}");
    }

    // The peer authors a volatile set: its stamp travels back the other way.
    commit(&mut bob, &mut synced, vec![cell(0, "H1", "=RAND()")]);
    assert_eq!(bob.value(key(0), "H1"), synced.value(key(0), "H1"), "a peer's stamp agrees with the receiver");
    assert_ne!(synced.value(key(0), "H1"), rand, "the peer's set draws a fresh value");

    // A snapshot handed to a late replica keeps them too, spill included.
    let snapshot = Snapshot::new(ann.document().image());
    let mut late = Replica::blank("late", Role::Edit);
    late.apply_snapshot(snapshot).expect("the late replica installs the snapshot");
    for at in ["A1", "B1", "C1", "D1", "E1", "D2", "E2", "F1", "G1"] {
        assert_eq!(late.value(key(0), at), ann.value(key(0), at), "the snapshot keeps volatile {at}");
    }
}
