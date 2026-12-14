//! Structural edits: moving what hangs off a sheet's lines, and rewriting the references a
//! workbook holds.
//!
//! Inserting or deleting rows and columns means two things at once. Cells move, and everything
//! pinned to a line moves with them: line formats, merges, conditional formats, validations,
//! tables (and their column lists), the autofilter, notes, links, cell pictures, sparklines,
//! floating objects per their [`AnchorMode`], PivotTables and the print area. At the same time
//! every reference the workbook holds is rewritten: formulas, legacy array ranges, defined names,
//! chart series, form-control links, PivotTable sources and the `xl("…")` literals of Python
//! cells.
//!
//! The engine's Insert/Delete Rows and Columns commands and the live-collaboration adapter both
//! need exactly that rule, and they live on different layers. The rule therefore stays here,
//! below both: a command path and a replicated change set move the same objects by the same
//! amounts. The file-format crate moves the raw anchors of kept drawing content with the same
//! [`shift_object_anchor`] rule (see `docs/collab/adapters.md`); [`Preserved::has_anchored_drawings`]
//! remains the test for whether a document image can invert such a line edit.

use std::sync::Arc;

use gridcraft_core::{CellRef, MAX_COLS, MAX_ROWS, RangeRef, Value};
use gridcraft_formula::adjust::{self, Axis, Edit};
use gridcraft_formula::{Anchor as RefAnchor, Expr, RefKind, Reference, SheetSel};

use crate::python::{BLOCKED, MAX_FORMULA_CHARS, PyCode};
use crate::{Anchor, AnchorMode, Cell, Formula, LineInfo, PivotDataCell, PivotLookup, Sheet, Table, TableColumn, Workbook};

/// Where a range lands after a structural edit, or `None` when the edit removes it.
///
/// The range is expressed on the edited sheet, so the adjustment runs with the same sheet as host
/// and target; the caller rewrites references that live on other sheets itself.
pub fn range_after(range: RangeRef, edit: &Edit) -> Option<RangeRef> {
    let expr = Expr::Ref(Reference {
        sheet: SheetSel::Current,
        kind: RefKind::Range(
            RefAnchor { row: range.start.row, col: range.start.col, row_abs: false, col_abs: false },
            RefAnchor { row: range.end.row, col: range.end.col, row_abs: false, col_abs: false },
        ),
    });
    match adjust::adjust(expr, "S", "S", edit) {
        Expr::Ref(reference) => Some(reference.range()),
        _ => None,
    }
}

/// Whether an edit moves legacy array ranges of the sheet it targets.
fn moves_arrays(edit: &Edit) -> bool {
    matches!(edit, Edit::Insert { .. } | Edit::Delete { .. } | Edit::InsertCells { .. } | Edit::DeleteCells { .. } | Edit::MoveColumns { .. })
}

/// A formula written for `first`, as seen from `at` (relative references shifted).
fn formula_at(formula: &str, first: CellRef, at: CellRef) -> String {
    if first == at {
        return formula.to_string();
    }
    match gridcraft_formula::parse(formula.trim_start_matches('=')) {
        Ok(expr) => gridcraft_formula::print(&adjust::shift_relative(expr, at.row as i64 - first.row as i64, at.col as i64 - first.col as i64)),
        Err(_) => formula.to_string(),
    }
}

/// Moves the relative references of a rule formula written for `first` so it reads the same cells
/// from `to`; text without relative references (constants, literal lists) stays as typed.
fn move_rule_formula(formula: &str, first: CellRef, to: CellRef) -> String {
    if first == to {
        return formula.to_string();
    }
    let moved = formula_at(formula, first, to);
    let has_relative = gridcraft_formula::parse(formula.trim_start_matches('=')).is_ok_and(|expr| gridcraft_formula::print(&expr) != moved);
    let eq = if formula.starts_with('=') { "=" } else { "" };
    if has_relative { format!("{eq}{moved}") } else { formula.to_string() }
}

/// A conditional format's or validation's formulas are written for its ranges' top-left cell.
/// When an edit moves its ranges (`moves`: each range before and after) so the top-left is
/// another cell, they are re-hosted at that cell where it stood before the edit; rewriting the
/// workbook's references for the edit then moves them as it moves a formula there. A range
/// moved whole keeps its cells in step, so its top-left stood where the range's offset says;
/// one cut short (its first cells deleted), or one whose own cells an insert or delete of cells
/// shifted only in part into its top-left, takes the cell that moved into its place.
/// `before` is every range the rule had before the edit (the formulas are written for their
/// top-left cell, which may lie in a range the edit removed).
pub fn rehost_rule(formulas: Vec<&mut String>, before: &[RangeRef], moves: &[(RangeRef, RangeRef)], edit: &Edit) {
    let (Some(from), Some(to)) = (RangeRef::top_left(before), RangeRef::top_left(&moves.iter().map(|(_, moved)| *moved).collect::<Vec<_>>())) else {
        return;
    };
    let whole = |(range, moved): &(RangeRef, RangeRef)| range.width() == moved.width() && range.height() == moved.height();
    let back = |cell: CellRef, (range, moved): &(RangeRef, RangeRef)| {
        CellRef::new(
            (i64::from(cell.row) - i64::from(moved.start.row) + i64::from(range.start.row)).max(0) as u32,
            (i64::from(cell.col) - i64::from(moved.start.col) + i64::from(range.start.col)).max(0) as u32,
        )
    };
    let holder = moves.iter().find(|(_, moved)| moved.contains(to));
    let same_shift = moves.iter().all(whole)
        && moves.windows(2).all(|pair| match pair {
            [a, b] => back(to, a) == back(to, b),
            _ => true,
        });
    // Inserting or deleting cells can shift part of a range and keep its size (cells deleted in
    // its first column only, say): when the cell the shift put at its top-left was one of the
    // rule's own cells, the formulas follow that cell.
    let shifted_in = matches!(edit, Edit::InsertCells { .. } | Edit::DeleteCells { .. })
        .then(|| pre_image(edit, to))
        .filter(|previous| *previous != to && before.iter().any(|range| range.contains(*previous)));
    let at = match holder {
        Some(_) if shifted_in.is_some() => shifted_in.unwrap_or(to),
        Some(pair) if whole(pair) => back(to, pair),
        Some(_) => pre_image(edit, to),
        None if same_shift => moves.first().map_or(to, |pair| back(to, pair)),
        None => pre_image(edit, to),
    };
    if at != from {
        for formula in formulas {
            *formula = move_rule_formula(formula, from, at);
        }
    }
}

/// Where the cell that `edit` puts at `cell` stood before it (`cell` itself when nothing moved it).
fn pre_image(edit: &Edit, cell: CellRef) -> CellRef {
    let (axis, count) = match *edit {
        Edit::Insert { axis, count, .. } | Edit::Delete { axis, count, .. } => (axis, count),
        Edit::InsertCells { axis, range } | Edit::DeleteCells { axis, range } => {
            (axis, if axis == Axis::Rows { range.height() } else { range.width() })
        }
        // A move takes ranges whole, which `rehost_rule` handles by their offset.
        Edit::Move { .. } | Edit::MoveToSheet { .. } | Edit::MoveColumns { .. } => return cell,
    };
    let along = |delta: i64| match axis {
        Axis::Rows => cell.offset(delta, 0),
        Axis::Cols => cell.offset(0, delta),
    };
    [Some(cell), along(i64::from(count)), along(-i64::from(count))]
        .into_iter()
        .flatten()
        .find(|previous| range_after(RangeRef::cell(*previous), edit).map(|range| range.start) == Some(cell))
        .unwrap_or(cell)
}

/// Why a reference rewrite was refused. The edit itself changes nothing: a caller applies the
/// whole set only after the rewrite succeeded.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RewriteError {
    /// A Python cell's rewritten code no longer fits in one cell (Excel's formula limit), so the
    /// edit is refused rather than dropping the code or keeping it naming the old cells.
    PythonTooLong { sheet: String, at: CellRef },
}

impl std::fmt::Display for RewriteError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RewriteError::PythonTooLong { sheet, at } => write!(
                f,
                "The edit would make the Python code in {}!{} longer than Excel's {MAX_FORMULA_CHARS}-character formula limit, so nothing was changed. Shorten the code first.",
                gridcraft_formula::quote_sheet(sheet),
                at.a1()
            ),
        }
    }
}

impl std::error::Error for RewriteError {}

/// Moves a floating object's anchor for a structural insert/delete, honouring its [`AnchorMode`]:
/// "don't move or size with cells" stays put; "move but don't size" follows its cell and keeps its
/// size; "move and size" is re-fitted to the lines it lands on. `corner` is the pre-edit
/// bottom-right line and offset (from [`anchor_corner`]); a line deleted out from under an edge
/// collapses that edge onto the nearest surviving line, shrinking the object.
fn shift_anchor(sheet: &Sheet, anchor: Anchor, corner: (u32, u32, f32, f32), axis: Axis, at: u32, map_line: &impl Fn(u32) -> Option<u32>) -> Anchor {
    if anchor.mode == AnchorMode::Absolute {
        return anchor;
    }
    let main = if axis == Axis::Rows { anchor.cell.row } else { anchor.cell.col };
    // A deleted anchor line collapses onto the line that takes its place.
    let nmain = map_line(main).unwrap_or(at);
    let (nr, nc) = if axis == Axis::Rows { (nmain, anchor.cell.col) } else { (anchor.cell.row, nmain) };
    if anchor.mode == AnchorMode::MoveOnly {
        return Anchor { cell: CellRef::new(nr, nc), ..anchor };
    }
    // Move and size: re-fit to the lines the object lands on. A far edge whose line was deleted
    // collapses onto the near cell, shrinking the object.
    let (tc, tr, tdx, tdy) = corner;
    let far = if axis == Axis::Rows { tr } else { tc };
    let nfar = map_line(far).unwrap_or(nmain);
    let (nbr, nbc) = if axis == Axis::Rows { (nfar, tc) } else { (tr, nfar) };
    let x1 = sheet.col_left(nc) + anchor.dx as f64;
    let y1 = sheet.row_top(nr) + anchor.dy as f64;
    let xn = sheet.col_left(nbc) + tdx as f64;
    let yn = sheet.row_top(nbr) + tdy as f64;
    Anchor {
        cell: CellRef::new(nr, nc),
        dx: anchor.dx,
        dy: anchor.dy,
        width: (xn - x1).max(0.0) as f32,
        height: (yn - y1).max(0.0) as f32,
        mode: anchor.mode,
    }
}

/// The bottom-right line and offset of a floating object's anchor, measured on the sheet as it is
/// before a line edit. Pair with [`shift_object_anchor`] after the edit.
pub fn object_anchor_corner(sheet: &Sheet, anchor: &Anchor) -> (u32, u32, f32, f32) {
    anchor_corner(sheet, anchor)
}

/// Moves one floating object's [`Anchor`] for `count` rows/columns inserted (`insert`) or deleted
/// at `at`. `sheet` is the document after the edit and `corner` is the pre-edit
/// [`object_anchor_corner`]. This is the rule [`Sheet::shift_features`] applies to the objects the
/// model holds; the file-format crate uses it for the raw anchors of kept drawing content.
pub fn shift_object_anchor(sheet: &Sheet, anchor: Anchor, corner: (u32, u32, f32, f32), axis: Axis, at: u32, count: u32, insert: bool) -> Anchor {
    let map_line = |v: u32| -> Option<u32> {
        if insert {
            if v >= at { v.checked_add(count) } else { Some(v) }
        } else if v < at {
            Some(v)
        } else if v >= at.saturating_add(count) {
            Some(v - count)
        } else {
            None
        }
    };
    shift_anchor(sheet, anchor, corner, axis, at, &map_line)
}

/// Bottom-right line of an anchor (the `to` marker of a two-cell anchor) and the offset of that
/// corner inside it, in points. Measured against the sheet's current geometry.
fn anchor_corner(sheet: &Sheet, anchor: &Anchor) -> (u32, u32, f32, f32) {
    let x2 = sheet.col_left(anchor.cell.col) + anchor.dx as f64 + anchor.width.max(0.0) as f64;
    let y2 = sheet.row_top(anchor.cell.row) + anchor.dy as f64 + anchor.height.max(0.0) as f64;
    let tc = sheet.col_at(x2);
    let tr = sheet.row_at(y2);
    (tc, tr, (x2 - sheet.col_left(tc)) as f32, (y2 - sheet.row_top(tr)) as f32)
}

impl Sheet {
    /// Moves everything attached to a sheet's lines for inserting (`insert`) or deleting `count`
    /// rows/columns of `axis` at `at`.
    ///
    /// Cells are the caller's job (their store has its own shift); this moves the rest: line
    /// formats, merges, conditional formats and their ranges, validations, tables and their
    /// column lists, the autofilter, cell pictures, notes, links, sparklines, floating objects,
    /// PivotTables and the print area. References are rewritten separately
    /// ([`Workbook::rewrite_refs`]), because they can live on any sheet.
    pub fn shift_features(&mut self, axis: Axis, at: u32, count: u32, insert: bool) {
        let limit = if axis == Axis::Rows { MAX_ROWS } else { MAX_COLS };
        let map_line = |v: u32| -> Option<u32> {
            if insert {
                if v >= at { v.checked_add(count) } else { Some(v) }
            } else if v < at {
                Some(v)
            } else if v >= at.saturating_add(count) {
                Some(v - count)
            } else {
                None
            }
        };
        let edit = if insert { Edit::Insert { axis, at, count } } else { Edit::Delete { axis, at, count } };
        let map_range = |range: RangeRef| range_after(range, &edit);
        let map_cell = |cell: CellRef| -> Option<CellRef> {
            match axis {
                Axis::Rows => map_line(cell.row).map(|row| CellRef::new(row, cell.col)),
                Axis::Cols => map_line(cell.col).map(|col| CellRef::new(cell.row, col)),
            }
        };
        // Floating objects: snapshot their bottom-right corners against the pre-shift geometry, so
        // a re-fit after the shift measures against the grid the object actually lands on.
        let object_corners: Vec<(u32, u32, f32, f32)> = self.object_anchors().map(|anchor| anchor_corner(self, anchor)).collect();
        // Line info.
        let lines = if axis == Axis::Rows { &mut self.rows } else { &mut self.cols };
        let old = std::mem::take(lines);
        for (line, info) in old {
            if let Some(next) = map_line(line)
                && next < limit
            {
                lines.insert(next, info);
            }
        }
        self.merges = self.merges.iter().filter_map(|range| map_range(*range)).filter(|range| !range.is_single()).collect();
        for format in self.cond_formats.iter_mut() {
            let before = std::mem::take(&mut format.ranges);
            let moves: Vec<(RangeRef, RangeRef)> = before.iter().filter_map(|range| map_range(*range).map(|moved| (*range, moved))).collect();
            format.ranges = moves.iter().map(|(_, moved)| *moved).collect();
            rehost_rule(format.rule.relative_formulas_mut(), &before, &moves, &edit);
        }
        for range in self.edit_ranges.iter_mut() {
            range.ranges = range.ranges.iter().filter_map(|range| map_range(*range)).collect();
        }
        self.edit_ranges.retain(|range| !range.ranges.is_empty());
        self.cond_formats.retain(|format| !format.ranges.is_empty());
        for validation in self.validations.iter_mut() {
            let before = std::mem::take(&mut validation.ranges);
            let moves: Vec<(RangeRef, RangeRef)> = before.iter().filter_map(|range| map_range(*range).map(|moved| (*range, moved))).collect();
            validation.ranges = moves.iter().map(|(_, moved)| *moved).collect();
            rehost_rule(validation.formulas_mut(), &before, &moves, &edit);
        }
        self.validations.retain(|validation| !validation.ranges.is_empty());
        for table in self.tables.iter_mut() {
            if let Some(range) = map_range(table.range) {
                if axis == Axis::Cols {
                    table.shift_columns(at, count, insert);
                }
                table.range = range;
            } else {
                table.range = RangeRef::default();
            }
        }
        self.tables.retain(|table| table.range != RangeRef::default() && !table.columns.is_empty());
        if let Some(filter) = self.autofilter.as_mut() {
            match map_range(filter.range) {
                Some(range) => filter.range = range,
                None => self.autofilter = None,
            }
        }
        self.cell_pictures = std::mem::take(&mut self.cell_pictures)
            .into_iter()
            .filter_map(|(cell, picture)| map_cell(cell).filter(CellRef::is_valid).map(|cell| (cell, picture)))
            .collect();
        self.comments =
            std::mem::take(&mut self.comments).into_iter().filter_map(|(cell, comment)| map_cell(cell).map(|cell| (cell, comment))).collect();
        self.hyperlinks =
            std::mem::take(&mut self.hyperlinks).into_iter().filter_map(|(cell, link)| map_cell(cell).map(|cell| (cell, link))).collect();
        // Floating objects follow their anchor lines per their [`AnchorMode`]. The new anchors are
        // computed against the post-shift grid first (the re-fit needs its sizes), then written
        // back in the same `object_anchors` order the corners were snapshotted in.
        let new_anchors: Vec<Anchor> =
            self.object_anchors().zip(&object_corners).map(|(anchor, &corner)| shift_anchor(self, *anchor, corner, axis, at, &map_line)).collect();
        for (anchor, next) in self.object_anchors_mut().zip(new_anchors) {
            *anchor = next;
        }
        self.sparklines.retain_mut(|sparkline| match map_cell(sparkline.cell) {
            Some(cell) => {
                sparkline.cell = cell;
                true
            }
            None => false,
        });
        if let Some(area) = self.print.print_area {
            self.print.print_area = map_range(area);
        }
        // PivotTables follow their report cells. A deleted anchor line collapses onto the line that
        // takes its place; a report deleted entirely has no last area until the next refresh.
        for pivot in self.pivots.iter_mut() {
            pivot.anchor = map_cell(pivot.anchor).unwrap_or_else(|| match axis {
                Axis::Rows => CellRef::new(at, pivot.anchor.col),
                Axis::Cols => CellRef::new(pivot.anchor.row, at),
            });
            let old = pivot.last_range;
            pivot.last_range = old.and_then(map_range);
            // GETPIVOTDATA's value cells are stored as offsets from the report's top-left cell, so
            // lines inserted or deleted inside the report move them as well. The moved cells go into
            // a new index (the shared one stays with the undo snapshots); a value cell deleted with
            // its line drops out, so it is #REF! rather than read from whatever took its place.
            let index = pivot.data_index.clone();
            if let (Some(old), Some(new), Some(cells)) = (old, pivot.last_range, index.cells()) {
                let (low, high) = if axis == Axis::Rows { (old.start.row, old.end.row) } else { (old.start.col, old.end.col) };
                let inside = at <= high && if insert { at > low } else { at.saturating_add(count) > low };
                if inside {
                    let moved: Vec<PivotDataCell> = cells
                        .iter()
                        .filter_map(|cell| {
                            let to = map_cell(CellRef::new(old.start.row.checked_add(cell.row)?, old.start.col.checked_add(cell.col)?))?;
                            Some(PivotDataCell { row: to.row.checked_sub(new.start.row)?, col: to.col.checked_sub(new.start.col)?, ..cell.clone() })
                        })
                        .collect();
                    let lookup = PivotLookup::default();
                    if !moved.is_empty() {
                        lookup.set_cells(moved);
                    }
                    pivot.data_index = lookup;
                }
            }
        }
    }

    /// A whole-line insert: [`Sheet::shift_features`] plus what a new line takes on itself — the
    /// format of the line before it and, for a column inserted inside a table, the new column's
    /// name in its header cell.
    ///
    /// Cells are the caller's job (they are shifted before this call). A column move uses
    /// [`Sheet::shift_features`] alone: it creates no line, so it inherits and names nothing.
    pub fn insert_lines(&mut self, axis: Axis, at: u32, count: u32) {
        self.shift_features(axis, at, count, true);
        self.inherit_line_format(axis, at, count);
        if axis == Axis::Cols {
            self.sync_inserted_table_headers(at, count);
        }
    }

    /// New lines take the format of the line before (Excel's "Format Same As Above"). Grouping is
    /// reset, so an inserted line is neither hidden nor collapsed with the one above it.
    fn inherit_line_format(&mut self, axis: Axis, at: u32, count: u32) {
        if at == 0 || count == 0 {
            return;
        }
        let limit = if axis == Axis::Rows { MAX_ROWS } else { MAX_COLS };
        let prev = if axis == Axis::Rows { self.rows.get(&(at - 1)).copied() } else { self.cols.get(&(at - 1)).copied() };
        let Some(info) = prev else { return };
        let end = at.saturating_add(count).min(limit);
        let lines = if axis == Axis::Rows { &mut self.rows } else { &mut self.cols };
        for line in at..end {
            lines.insert(line, LineInfo { hidden: false, outline: 0, collapsed: false, ..info });
        }
    }

    /// [`Table::shift_columns`] adds a column for each line inserted inside a table; this writes
    /// the new column's name into its header cell, as the app did after the edit. The header text
    /// then already matches the table column, so `tables::sync_headers` leaves it alone.
    fn sync_inserted_table_headers(&mut self, at: u32, count: u32) {
        if count == 0 || self.tables.is_empty() {
            return;
        }
        let mut headers: Vec<(CellRef, String)> = Vec::new();
        for table in &self.tables {
            if !table.header_row || at <= table.range.start.col || at.saturating_add(count) > table.range.end.col {
                continue;
            }
            let index = (at - table.range.start.col) as usize;
            for (offset, column) in table.columns.iter().skip(index).take(count as usize).enumerate() {
                let cell = CellRef::new(table.range.start.row, at + offset as u32);
                headers.push((cell, column.name.clone()));
            }
        }
        for (cell, name) in headers {
            let style = self.style_id(cell);
            self.cells.set(cell, Cell::styled(Value::text(name), style));
        }
    }
}

impl Table {
    /// Columns inserted inside a table become new table columns (named so that no other column
    /// shares the name); deleted ones leave it.
    pub fn shift_columns(&mut self, at: u32, count: u32, insert: bool) {
        if insert {
            if at > self.range.start.col && at <= self.range.end.col {
                let index = (at - self.range.start.col) as usize;
                let mut next = self.columns.len();
                for offset in 0..count as usize {
                    let name = loop {
                        next += 1;
                        let name = format!("Column{next}");
                        if !self.columns.iter().any(|column| column.name.eq_ignore_ascii_case(&name)) {
                            break name;
                        }
                    };
                    let column = TableColumn { name, ..Default::default() };
                    self.columns.insert((index + offset).min(self.columns.len()), column);
                }
            }
            return;
        }
        let low = at.max(self.range.start.col);
        let high = at.saturating_add(count).min(self.range.end.col + 1);
        if high > low {
            let start = (low - self.range.start.col) as usize;
            let end = (high - self.range.start.col) as usize;
            if end <= self.columns.len() {
                self.columns.drain(start..end);
            }
        }
    }
}

impl Workbook {
    /// Rewrites every reference the workbook holds for a structural edit on `target`: formulas,
    /// legacy array ranges (only when the edit is on the formula's own sheet), defined names,
    /// chart series and source blocks, form-control links, and the `xl("…")` literals in Python
    /// cells.
    ///
    /// A Python cell whose rewritten code no longer fits in one cell refuses the whole edit with
    /// [`RewriteError::PythonTooLong`], so no code is lost and none keeps a reference the edit
    /// moved. A cell whose reference was deleted or resized has a stale cached result, so it
    /// becomes new code (`#BLOCKED!`) and shows nothing until it runs again.
    pub fn rewrite_refs(&mut self, target: &str, edit: &Edit) -> Result<(), RewriteError> {
        self.rewrite_refs_many(target, std::slice::from_ref(edit))
    }

    /// [`Workbook::rewrite_refs`] with the cell formulas it visits narrowed to `cells` (one list
    /// per sheet, the cells whose formula the edit can change). The caller's list is trusted: it
    /// is the answer of an index that followed the same edit (a recalculation graph names the
    /// formulas that read the edited sheet past the edit), so a cell left out keeps its text. Every
    /// other holder, the legacy array ranges and the Python literals are visited as usual.
    ///
    /// This is how a line edit avoids parsing every formula in a large workbook: only the formulas
    /// the edit can reach are transformed, and the rest are not even read.
    pub fn rewrite_refs_visiting(&mut self, target: &str, edit: &Edit, cells: &[Vec<CellRef>]) -> Result<(), RewriteError> {
        self.rewrite_refs_many_within(target, std::slice::from_ref(edit), Some(cells))
    }

    /// [`Workbook::rewrite_refs_visiting`] for several edits applied in order: `cells` is one list
    /// per sheet, sorted by cell, of the formulas the edits can change. A line command that
    /// removes several separate areas reaches the same way a single one does.
    pub fn rewrite_refs_many_visiting(&mut self, target: &str, edits: &[Edit], cells: &[Vec<CellRef>]) -> Result<(), RewriteError> {
        self.rewrite_refs_many_within(target, edits, Some(cells))
    }

    /// [`Workbook::rewrite_refs`] for several edits applied in order, visiting each reference
    /// once: a line command that removes many separate areas stays linear in the workbook.
    pub fn rewrite_refs_many(&mut self, target: &str, edits: &[Edit]) -> Result<(), RewriteError> {
        self.rewrite_refs_many_within(target, edits, None)
    }

    /// [`Workbook::rewrite_refs_many`], with `within` narrowing the cell formulas it transforms
    /// (see [`Workbook::rewrite_refs_visiting`]).
    fn rewrite_refs_many_within(&mut self, target: &str, edits: &[Edit], within: Option<&[Vec<CellRef>]>) -> Result<(), RewriteError> {
        // The single walker over every place a workbook holds a reference (cell formulas, defined
        // names, conditional formats and validations, chart series and sources, sparklines,
        // PivotTable sources and control links) is [`Workbook::rewrite_references`]; the structural
        // rule adds the legacy array ranges and the Python literals that walker leaves out.
        let adjust_all = |host: &str, expr: Expr| edits.iter().fold(expr, |expr, edit| adjust::adjust(expr, host, target, edit));
        self.rewrite_references_within(&|host, expr| adjust_all(host.name, expr), within);
        // Rows and columns inserted or deleted on the target sheet move its legacy array ranges
        // too (a cut moves its arrays itself). A sheet with none is not walked, and the count is
        // read before the sheet is copied for writing.
        if edits.iter().any(moves_arrays)
            && let Some(index) = self.sheet_index(target)
            && self.array_formulas_in(index) > 0
            && let Some(sheet) = self.sheet_mut(index)
        {
            let arrays: Vec<(CellRef, Arc<Formula>)> = sheet
                .cells
                .iter()
                .filter_map(|(cell, data)| data.formula.clone().filter(|formula| formula.array.is_some()).map(|formula| (cell, formula)))
                .collect();
            for (cell, formula) in arrays {
                let array = edits
                    .iter()
                    .filter(|edit| moves_arrays(edit))
                    .fold(formula.array, |array, edit| array.and_then(|range| range_after(range, edit)));
                if array != formula.array {
                    sheet.cells.update(cell, |data| data.formula = Some(Arc::new(Formula { array, ..(*formula).clone() })));
                }
            }
        }
        self.rewrite_python_refs(&|host, expr| adjust_all(host, expr))
    }

    /// Legacy array formulas on one sheet: the store's count, or a count once (remembered when the
    /// sheet is not shared) after an in-place edit left it unknown.
    fn array_formulas_in(&mut self, index: usize) -> usize {
        let Some(shared) = self.sheets.get_mut(index) else { return 0 };
        if let Some(count) = shared.cells.array_formulas() {
            return count;
        }
        match Arc::get_mut(shared) {
            Some(sheet) => sheet.cells.count_array_formulas(),
            None => shared.cells.iter().filter(|(_, cell)| cell.formula.as_ref().is_some_and(|formula| formula.array.is_some())).count(),
        }
    }

    /// Python cells on one sheet of the workbook: the store's count, or a count once (remembered
    /// when the sheet is not shared) after an in-place edit left it unknown.
    fn python_cells_in(&mut self, index: usize) -> usize {
        let Some(shared) = self.sheets.get_mut(index) else { return 0 };
        if let Some(count) = shared.cells.python_cells() {
            return count;
        }
        match Arc::get_mut(shared) {
            Some(sheet) => sheet.cells.count_python_cells(),
            None => shared.cells.iter().filter(|(_, cell)| cell.py.is_some()).count(),
        }
    }

    /// Rewrites every reference a floating object holds: a chart's series values, categories,
    /// name and bubble sizes, the source block it was made from, and a form control's linked
    /// cell. Text that does not parse is kept; a source block that no longer exists is dropped.
    pub fn rewrite_cell_links(&mut self, f: impl Fn(&str, Expr) -> Expr) {
        for index in 0..self.sheets.len() {
            let Some(host) =
                self.sheets.get(index).filter(|sheet| !sheet.charts.is_empty() || !sheet.controls.is_empty()).map(|sheet| sheet.name.clone())
            else {
                continue;
            };
            let Some(sheet) = self.sheet_mut(index) else { continue };
            let fix = |text: &str| -> String {
                match gridcraft_formula::parse(text) {
                    Ok(expr) => gridcraft_formula::print(&f(&host, expr)),
                    Err(_) => text.to_string(),
                }
            };
            for chart in sheet.charts.iter_mut() {
                chart.source = chart.source.as_deref().map(fix).filter(|source| !source.contains("#REF!"));
                for series in chart.series.iter_mut() {
                    series.values = fix(&series.values);
                    series.categories = series.categories.as_deref().map(fix);
                    series.name = series.name.as_deref().map(fix);
                    series.bubble_sizes = series.bubble_sizes.as_deref().map(fix);
                }
            }
            for control in sheet.controls.iter_mut() {
                control.link = control.link.as_deref().map(fix);
            }
        }
    }

    /// Rewrites the `xl("…")` literals in every Python cell with `f`, which maps a reference held
    /// on sheet `host` to its new form. A literal is only replaced when the reference it names
    /// changed, and text that does not parse is kept. A cell's cached result is kept while its
    /// references still name the same data (a rename, a move); a reference the edit deleted
    /// (`#REF!`), or one that grew or shrank (rows or columns inserted or deleted inside it),
    /// leaves the result stale, so the cell becomes new code (`#BLOCKED!`).
    pub fn rewrite_python_refs(&mut self, f: &impl Fn(&str, Expr) -> Expr) -> Result<(), RewriteError> {
        for index in 0..self.sheets.len() {
            // A sheet with no Python cell is not walked: the count is kept as the store changes.
            if self.python_cells_in(index) == 0 {
                continue;
            }
            let Some(sheet) = self.sheets.get(index) else { continue };
            let host = sheet.name.clone();
            let mut rewritten: Vec<(CellRef, String, bool)> = Vec::new();
            for (cell, data) in sheet.cells.iter() {
                let Some(py) = &data.py else { continue };
                let mut lost = false;
                let changed = crate::python::rewrite_xl(&py.code, |reference| {
                    let expr = gridcraft_formula::parse(reference).ok()?;
                    let before = gridcraft_formula::print(&expr);
                    let after = gridcraft_formula::print(&f(&host, expr));
                    lost |= (after.contains("#REF!") && !before.contains("#REF!")) || area_shape(&before) != area_shape(&after);
                    (after != before).then_some(after)
                });
                if let Some(code) = changed {
                    python_fits(&PyCode { code: code.clone(), object: py.object, ..Default::default() }, &host, cell)?;
                    rewritten.push((cell, code, lost));
                }
            }
            if rewritten.is_empty() {
                continue;
            }
            let Some(sheet) = self.sheet_mut(index) else { continue };
            for (cell, code, lost) in rewritten {
                // The cell keeps its Python code and only the code's text changes: the store's
                // count stays exact.
                sheet.cells.update(cell, |data| {
                    let Some(py) = data.py.as_mut() else { return };
                    let py = Arc::make_mut(py);
                    py.code = code;
                    if lost {
                        py.output = None;
                        data.value = BLOCKED;
                    }
                });
            }
        }
        Ok(())
    }
}

impl crate::Preserved {
    /// Whether the sheet keeps drawing content whose anchors live in raw legacy XML: form controls
    /// and OLE objects kept as a VML drawing or their own sheet elements. A line edit moves them
    /// through the file-format crate, but the parts are not in a document image, so a structural
    /// undo of that edit cannot put them back. Kept printer settings, header and footer pictures
    /// and query tables are not positional and do not block an undo.
    pub fn has_anchored_drawings(&self) -> bool {
        self.vml.is_some() || self.elements.iter().any(|element| matches!(element.slot.as_str(), "controls" | "oleObjects"))
    }
}

/// The size of the area a reference names, used to tell a moved reference (same shape) from one
/// the edit grew or shrank.
fn area_shape(reference: &str) -> Option<(u32, u32)> {
    let range = RangeRef::parse(reference.rsplit('!').next()?)?;
    Some((range.height(), range.width()))
}

/// Refuses Python code an edit has made longer than one cell holds: the limit `python.set`
/// enforces and opening a file applies. The edit is refused rather than made, so no code is lost
/// and none keeps a reference the edit moved.
fn python_fits(py: &PyCode, sheet: &str, at: CellRef) -> Result<(), RewriteError> {
    if py.fits() { Ok(()) } else { Err(RewriteError::PythonTooLong { sheet: sheet.to_owned(), at }) }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(a1: &str) -> CellRef {
        CellRef::parse(a1).expect("a cell")
    }

    /// The two holders the narrowed walk leaves out are still visited when they are there: a line
    /// below the data reaches no cell formula, yet a Python literal that names a moved row is
    /// rewritten and a legacy array range shifts with its line.
    #[test]
    fn a_line_below_the_data_still_rewrites_python_and_moves_arrays() {
        let mut wb = Workbook::new();
        if let Some(sheet) = wb.sheet_mut(0) {
            sheet.name = "Data".into();
            sheet.cells.set(at("A1"), Cell::value(Value::Number(1.0)));
            sheet.cells.set(at("C1"), Cell { py: Some(Arc::new(PyCode::new("xl(\"Data!A6\")"))), ..Default::default() });
            let mut array = Formula::new("=A6:A8*2");
            array.array = Some(RangeRef::rows(5, 7));
            sheet.cells.set(at("A6"), Cell { formula: Some(Arc::new(array)), ..Default::default() });
        }
        let edit = adjust::Edit::Insert { axis: Axis::Rows, at: 5, count: 1 };
        let plan = vec![Vec::new()];
        wb.rewrite_refs_visiting("Data", &edit, &plan).expect("the rewrite");
        let sheet = wb.sheet(0).expect("Data");
        let code = sheet.cell(at("C1")).and_then(|cell| cell.py.as_ref()).map(|py| py.code.clone());
        assert_eq!(code.as_deref(), Some("xl(\"Data!A7\")"), "the Python literal follows the moved row");
        let array = sheet.cell(at("A6")).and_then(|cell| cell.formula.as_ref()).and_then(|formula| formula.array);
        assert_eq!(array, Some(RangeRef::rows(6, 8)), "the array range follows its line");
    }

    /// The counts decide whether the walk happens at all; an in-place edit that could have changed
    /// one makes the next rewrite count again instead of trusting a stale zero.
    #[test]
    fn an_in_place_edit_does_not_hide_a_python_cell() {
        let mut wb = Workbook::new();
        if let Some(sheet) = wb.sheet_mut(0) {
            sheet.name = "Data".into();
            sheet.cells.set(at("A6"), Cell::value(Value::Number(1.0)));
            sheet.cells.set(at("C1"), Cell { py: Some(Arc::new(PyCode::new("xl(\"Data!A6\")"))), ..Default::default() });
        }
        // A style edit through the mutable cell access may change any cell's content next.
        if let Some(cell) = wb.sheet_mut(0).and_then(|sheet| sheet.cells.get_mut(at("C1"))) {
            cell.style = crate::StyleId::DEFAULT;
        }
        assert_eq!(wb.sheets[0].cells.python_cells(), None, "the count is no longer known");
        let edit = adjust::Edit::Insert { axis: Axis::Rows, at: 5, count: 1 };
        let plan = [Vec::new()];
        wb.rewrite_refs_visiting("Data", &edit, &plan).expect("the rewrite");
        let code = wb.sheet(0).and_then(|sheet| sheet.cell(at("C1"))).and_then(|cell| cell.py.as_ref()).map(|py| py.code.clone());
        assert_eq!(code.as_deref(), Some("xl(\"Data!A7\")"), "a cell the count had not seen is still rewritten");
    }
}
