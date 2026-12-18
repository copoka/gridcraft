//! Reference adjustment: copying formulas, inserting/deleting rows and columns, moving cells,
//! renaming and deleting sheets.

use gridcraft_core::{CellError, CellRef, MAX_COLS, MAX_ROWS, RangeRef};

use crate::ast::{Anchor, BinOp, Expr, RefKind, Reference, SheetSel, clamp_anchor};

/// Copy/fill: relative parts move by `(dr, dc)`. References pushed off the sheet become `#REF!`.
pub fn shift_relative(e: Expr, dr: i64, dc: i64) -> Expr {
    e.map(&mut |x| match x {
        Expr::Ref(r) => match shift_ref(r, dr, dc) {
            Some(r) => Expr::Ref(r),
            None => Expr::Error(CellError::Ref),
        },
        other => other,
    })
}

/// Defined names: relative parts move by `(dr, dc)`, wrapping around the sheet's edges. Files
/// store a name's relative references as seen from A1 (a name for "the cell to the left" defined
/// in B1 is `Sheet1!XFD1`), and a use in another cell moves them by that cell's offset from A1.
pub fn shift_relative_wrapping(e: Expr, dr: i64, dc: i64) -> Expr {
    let wrap = |v: u32, abs: bool, d: i64, max: u32| if abs { v } else { (v as i64 + d).rem_euclid(max as i64) as u32 };
    let anchor = |a: Anchor| Anchor { row: wrap(a.row, a.row_abs, dr, MAX_ROWS), col: wrap(a.col, a.col_abs, dc, MAX_COLS), ..a };
    e.map(&mut |x| match x {
        Expr::Ref(r) => {
            let kind = match r.kind {
                RefKind::Cell(a) => RefKind::Cell(anchor(a)),
                RefKind::Range(a, b) => RefKind::Range(anchor(a), anchor(b)),
                RefKind::Rows(r0, a0, r1, a1) => RefKind::Rows(wrap(r0, a0, dr, MAX_ROWS), a0, wrap(r1, a1, dr, MAX_ROWS), a1),
                RefKind::Cols(c0, a0, c1, a1) => RefKind::Cols(wrap(c0, a0, dc, MAX_COLS), a0, wrap(c1, a1, dc, MAX_COLS), a1),
            };
            Expr::Ref(Reference { sheet: r.sheet, kind })
        }
        other => other,
    })
}

/// Paste Special ▸ Transpose: the cell holding the formula moves from `src` to `dest`, so every
/// reference turns a quarter turn with it — its row offset becomes its column offset and the other
/// way round, `(r, c)` → `dest + (c − src.col, r − src.row)`.
///
/// As Excel writes it out: a reference that pins a row or a column with `$` is left exactly as it
/// stands, a whole-row or whole-column reference comes back as a cell range whose open side runs
/// from the transposed far edge of the sheet, and a result that falls off the grid becomes `#REF!`.
pub fn transpose_relative(e: Expr, src: CellRef, dest: CellRef) -> Expr {
    e.map(&mut |x| match x {
        Expr::Ref(r) if !has_absolute(&r) => match transpose_ref(&r, src, dest) {
            Some(r) => Expr::Ref(r),
            None => Expr::Error(CellError::Ref),
        },
        other => other,
    })
}

/// Whether any end of the reference pins a row or a column with `$`.
fn has_absolute(r: &Reference) -> bool {
    let abs = |a: &Anchor| a.row_abs || a.col_abs;
    match &r.kind {
        RefKind::Cell(a) => abs(a),
        RefKind::Range(a, b) => abs(a) || abs(b),
        RefKind::Rows(_, a0, _, a1) | RefKind::Cols(_, a0, _, a1) => *a0 || *a1,
    }
}

/// Where an end lands after the turn: its column drives the new row, its row the new column.
fn transpose_anchor(a: &Anchor, src: CellRef, dest: CellRef) -> Option<(u32, u32)> {
    clamp_anchor(dest.row as i64 + a.col as i64 - src.col as i64, dest.col as i64 + a.row as i64 - src.row as i64)
}

/// Turns one reference with `src` → `dest`: `None` when an end falls outside the sheet, which
/// the caller turns into `#REF!`.
fn transpose_ref(r: &Reference, src: CellRef, dest: CellRef) -> Option<Reference> {
    let kind = match &r.kind {
        RefKind::Cell(a) => {
            let (row, col) = transpose_anchor(a, src, dest)?;
            RefKind::Cell(Anchor { row, col, ..*a })
        }
        RefKind::Range(a, b) => {
            let (row, col) = transpose_anchor(a, src, dest)?;
            let (row2, col2) = transpose_anchor(b, src, dest)?;
            RefKind::Range(Anchor { row, col, ..*a }, Anchor { row: row2, col: col2, ..*b })
        }
        // A whole row turns into a cell range: its rows become columns, while its open columns
        // become rows pinned with `$` — from the transposed first column down to the last row.
        RefKind::Rows(r0, _, r1, _) => {
            let (row, col) = clamp_anchor(dest.row as i64 - src.col as i64, dest.col as i64 + *r0 as i64 - src.row as i64)?;
            let (row2, col2) = clamp_anchor(MAX_ROWS as i64 - 1, dest.col as i64 + *r1 as i64 - src.row as i64)?;
            RefKind::Range(Anchor { row, col, row_abs: true, col_abs: false }, Anchor { row: row2, col: col2, row_abs: true, col_abs: false })
        }
        // A whole column likewise: its columns become rows, its open rows become columns up to XFD.
        RefKind::Cols(c0, _, c1, _) => {
            let (row, col) = clamp_anchor(dest.row as i64 + *c0 as i64 - src.col as i64, dest.col as i64 - src.row as i64)?;
            let (row2, col2) = clamp_anchor(dest.row as i64 + *c1 as i64 - src.col as i64, MAX_COLS as i64 - 1)?;
            RefKind::Range(Anchor { row, col, row_abs: false, col_abs: true }, Anchor { row: row2, col: col2, row_abs: false, col_abs: true })
        }
    };
    Some(Reference { sheet: r.sheet.clone(), kind })
}

/// Whether the formula has a relative (no `$`) row or column anywhere.
pub fn has_relative_refs(e: &Expr) -> bool {
    e.references().iter().any(|r| match r.kind {
        RefKind::Cell(a) => !a.row_abs || !a.col_abs,
        RefKind::Range(a, b) => !a.row_abs || !a.col_abs || !b.row_abs || !b.col_abs,
        RefKind::Rows(_, a0, _, a1) | RefKind::Cols(_, a0, _, a1) => !a0 || !a1,
    })
}

fn shift_anchor(a: &Anchor, dr: i64, dc: i64) -> Option<Anchor> {
    let row = if a.row_abs { a.row as i64 } else { a.row as i64 + dr };
    let col = if a.col_abs { a.col as i64 } else { a.col as i64 + dc };
    let (row, col) = clamp_anchor(row, col)?;
    Some(Anchor { row, col, ..*a })
}

fn shift_line(v: u32, abs: bool, d: i64, max: u32) -> Option<u32> {
    if abs {
        return Some(v);
    }
    let n = v as i64 + d;
    if (0..max as i64).contains(&n) { Some(n as u32) } else { None }
}

fn shift_ref(r: Reference, dr: i64, dc: i64) -> Option<Reference> {
    let kind = match &r.kind {
        RefKind::Cell(a) => RefKind::Cell(shift_anchor(a, dr, dc)?),
        RefKind::Range(a, b) => RefKind::Range(shift_anchor(a, dr, dc)?, shift_anchor(b, dr, dc)?),
        RefKind::Rows(r0, a0, r1, a1) => RefKind::Rows(shift_line(*r0, *a0, dr, MAX_ROWS)?, *a0, shift_line(*r1, *a1, dr, MAX_ROWS)?, *a1),
        RefKind::Cols(c0, a0, c1, a1) => RefKind::Cols(shift_line(*c0, *a0, dc, MAX_COLS)?, *a0, shift_line(*c1, *a1, dc, MAX_COLS)?, *a1),
    };
    Some(Reference { sheet: r.sheet, kind })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Axis {
    Rows,
    Cols,
}

/// A structural edit on one sheet.
#[derive(Clone, Debug, PartialEq)]
pub enum Edit {
    /// Insert `count` rows/cols before index `at`.
    Insert { axis: Axis, at: u32, count: u32 },
    /// Delete `count` rows/cols starting at `at`.
    Delete { axis: Axis, at: u32, count: u32 },
    /// Cut-paste of a block: references into `from` now point into the block at `to` (top-left).
    Move { from: RangeRef, to_row: u32, to_col: u32 },
    /// Whole columns moved the way `sheet.moveColumns` does it: `count` columns standing at `from`
    /// are laid down at the boundary `before`, as make room, move the block and close the hole
    /// net out to. One pass applies the same three adjustments, in the same order, that three
    /// rewrites would.
    MoveColumns { from: u32, count: u32, before: u32 },
    /// Insert Cells shifting down (`Rows`) or right (`Cols`): the cells of `range` and those
    /// below (right of) it move by its height (width), within its columns (rows) only.
    InsertCells { axis: Axis, range: RangeRef },
    /// Delete Cells shifting up (`Rows`) or left (`Cols`): `range` goes and the cells below
    /// (right of) it move back by its height (width), within its columns (rows) only.
    DeleteCells { axis: Axis, range: RangeRef },
    /// Cut-paste to another sheet; fully contained references follow the destination sheet too.
    MoveToSheet { from: RangeRef, to_sheet: String, to_row: u32, to_col: u32 },
}

/// Whether `r`, in a formula living on sheet `host`, points into sheet `target`.
fn on_target(r: &Reference, host: &str, target: &str) -> bool {
    on_target_same(r, target, host.eq_ignore_ascii_case(target))
}

/// [`on_target`] with whether the formula's own sheet is the edited one worked out once for the
/// whole formula: a tree walk adjusts every reference under that sheet without comparing the
/// sheet names again.
#[inline(always)]
fn on_target_same(r: &Reference, target: &str, same_host: bool) -> bool {
    match &r.sheet {
        SheetSel::Current => same_host,
        SheetSel::Named(n) => n.eq_ignore_ascii_case(target),
        SheetSel::Span(..) => false,
    }
}

/// Whether [`adjust`] would change `r`. It runs the same [`adjust_ref`] on a copy without the
/// sheet name, so no name is copied: the adjustment reads only the position, and the sheet a cut
/// to another sheet assigns is compared afterwards.
fn ref_changes(r: &Reference, edit: &Edit) -> bool {
    let probe = Reference { sheet: SheetSel::Current, kind: r.kind.clone() };
    match adjust_ref(probe, edit) {
        None => true,
        Some(p) => p.kind != r.kind || (p.sheet != SheetSel::Current && p.sheet != r.sheet),
    }
}

/// Whether [`adjust`] would change the formula `e` at all, without copying or rebuilding it.
fn changes(e: &Expr, host: &str, target: &str, edit: &Edit) -> bool {
    let mut changed = false;
    e.walk(&mut |x| {
        if !changed && let Expr::Ref(r) = x {
            changed = on_target(r, host, target) && ref_changes(r, edit);
        }
    });
    changed
}

/// Whether the edits apply in order to a reference would move it, as [`changes`] asks for one
/// edit and [`adjust_clone_many`] moves the tree: a reference an earlier edit carried to another
/// sheet is not reached by the later edits, and a deleted one counts as changed. Borrows the
/// tree without allocating.
pub fn changes_many(e: &Expr, host: &str, target: &str, edits: &[Edit]) -> bool {
    if edits.is_empty() {
        return false;
    }
    let same_host = host.eq_ignore_ascii_case(target);
    changes_any(e, target, same_host, edits)
}

/// Whether a reference held on a sheet can be reached by an edit of `target`: the same sheet for
/// an unqualified reference (`same_host` is worked out once for the whole formula).
fn reached(r: &Reference, target: &str, same_host: bool) -> bool {
    match &r.sheet {
        SheetSel::Current => same_host,
        SheetSel::Named(n) => n.eq_ignore_ascii_case(target),
        SheetSel::Span(..) => false,
    }
}

fn ref_moves(r: &Reference, target: &str, same_host: bool, edits: &[Edit]) -> bool {
    if !reached(r, target, same_host) {
        return false;
    }
    if let [edit] = edits {
        if let Edit::MoveColumns { from, count, before } = edit
            && *count != 0
            && let RefKind::Cell(a) = &r.kind
            && a.row < MAX_ROWS
        {
            return move_columns_col(a.col, *from, *count, *before) != Some(a.col);
        }
        return match adjust_ref(r.clone(), edit) {
            Some(next) => next != *r,
            None => true,
        };
    }
    let mut cur = r.clone();
    for edit in edits {
        if !reached(&cur, target, same_host) {
            continue;
        }
        let before = cur.clone();
        match adjust_ref(cur, edit) {
            Some(next) => {
                if next != before {
                    return true;
                }
                cur = next;
            }
            None => return true,
        }
    }
    false
}

fn changes_any(e: &Expr, target: &str, same_host: bool, edits: &[Edit]) -> bool {
    // A long left spine of operators is followed in a loop, as `adjust_in_place` does.
    let mut node = e;
    loop {
        match node {
            Expr::Binary(_, a, b) => {
                if changes_any(b, target, same_host, edits) {
                    return true;
                }
                node = a;
            }
            Expr::Unary(_, inner) | Expr::Paren(inner) => node = inner,
            Expr::Array(rows) => return rows.iter().flatten().any(|x| changes_any(x, target, same_host, edits)),
            Expr::Call(_, args) => return args.iter().any(|x| changes_any(x, target, same_host, edits)),
            Expr::Invoke(callee, args) => {
                return changes_any(callee, target, same_host, edits) || args.iter().any(|x| changes_any(x, target, same_host, edits));
            }
            Expr::Ref(r) => return ref_moves(r, target, same_host, edits),
            _ => return false,
        }
    }
}

/// Adjusts a formula living on sheet `host` after `edit` on sheet `target`.
pub fn adjust(e: Expr, host: &str, target: &str, edit: &Edit) -> Expr {
    e.map(&mut |x| match x {
        Expr::Ref(r) if on_target(&r, host, target) => match adjust_ref(r, edit) {
            Some(r) => Expr::Ref(r),
            None => Expr::Error(CellError::Ref),
        },
        other => other,
    })
}

/// [`adjust`] for a borrowed formula: `None` when the edit leaves it exactly as it is, so a
/// caller can skip unaffected formulas without copying, rebuilding or printing them.
pub fn adjust_if_changed(e: &Expr, host: &str, target: &str, edit: &Edit) -> Option<Expr> {
    changes(e, host, target, edit).then(|| adjust(e.clone(), host, target, edit))
}

/// [`adjust`] in place on an owned tree: transforms every reference of `e` for `edit` the way
/// `adjust(e, ...)` would and answers whether any reference changed. A caller holding a tree it
/// already owns avoids the closure dispatch, the second tree and the compare `adjust_if_changed`
/// would pay; a chain of operators is followed without recursing on its left spine.
pub fn adjust_in_place(e: &mut Expr, host: &str, target: &str, edit: &Edit) -> bool {
    let mut changed = false;
    let mut node = &mut *e;
    loop {
        match node {
            Expr::Binary(_, a, b) => {
                changed |= adjust_in_place(b, host, target, edit);
                node = &mut **a;
            }
            Expr::Unary(_, inner) | Expr::Paren(inner) => node = &mut **inner,
            Expr::Array(rows) => {
                for row in rows {
                    for x in row {
                        changed |= adjust_in_place(x, host, target, edit);
                    }
                }
                return changed;
            }
            Expr::Call(_, args) => {
                for arg in args {
                    changed |= adjust_in_place(arg, host, target, edit);
                }
                return changed;
            }
            Expr::Invoke(callee, args) => {
                changed |= adjust_in_place(callee, host, target, edit);
                for arg in args {
                    changed |= adjust_in_place(arg, host, target, edit);
                }
                return changed;
            }
            Expr::Ref(r) => {
                if !on_target(r, host, target) {
                    return changed;
                }
                let next = adjust_ref(r.clone(), edit);
                return match next {
                    Some(new) => {
                        if new != *r {
                            *r = new;
                            true
                        } else {
                            changed
                        }
                    }
                    None => {
                        *node = Expr::Error(CellError::Ref);
                        true
                    }
                };
            }
            _ => return changed,
        }
    }
}

/// [`adjust_in_place`] on a borrowed tree: builds the adjusted owned tree in one walk of `e`,
/// none of the intermediate clone-then-adjust passes. Returns `None` when the edits leave every
/// reference exactly as it is. Several edits are applied in order to each reference, the way
/// [`adjust_in_place`] applies them to a tree.
pub fn adjust_clone_many(e: &Expr, host: &str, target: &str, edits: &[Edit]) -> Option<Expr> {
    adjust_clone_many_same_host(e, target, host.eq_ignore_ascii_case(target), edits)
}

/// [`adjust_clone_many`] with the formula's own sheet already compared to `target`
/// (`same_host`): a rewrite of many formulas living on one sheet compares the two names once
/// instead of on every formula.
pub fn adjust_clone_many_same_host(e: &Expr, target: &str, same_host: bool, edits: &[Edit]) -> Option<Expr> {
    let mut changed = false;
    let out = clone_adjusted(e, target, same_host, edits, &mut changed);
    changed.then_some(out)
}

/// [`adjust_clone_many`] for one edit.
pub fn adjust_clone(e: &Expr, host: &str, target: &str, edit: &Edit) -> Option<Expr> {
    adjust_clone_many(e, host, target, std::slice::from_ref(edit))
}

/// The owned tree [`adjust_clone_many`] answers, with `changed` recording whether any reference
/// moved. A long left spine of operators is followed in a loop, as [`adjust_in_place`] does.
fn clone_adjusted(e: &Expr, target: &str, same_host: bool, edits: &[Edit], changed: &mut bool) -> Expr {
    if let Expr::Binary(op, a, b) = e
        && !matches!(**a, Expr::Binary(..))
    {
        let a = clone_adjusted(a, target, same_host, edits, changed);
        let b = clone_adjusted(b, target, same_host, edits, changed);
        return Expr::Binary(*op, Box::new(a), Box::new(b));
    }
    let mut spine: Vec<(BinOp, Expr)> = Vec::new();
    let mut node = e;
    while let Expr::Binary(op, a, b) = node {
        spine.push((*op, clone_adjusted(b, target, same_host, edits, changed)));
        node = a;
    }
    let mut acc = clone_leaf(node, target, same_host, edits, changed);
    while let Some((op, b)) = spine.pop() {
        acc = Expr::Binary(op, Box::new(acc), Box::new(b));
    }
    acc
}

fn clone_leaf(e: &Expr, target: &str, same_host: bool, edits: &[Edit], changed: &mut bool) -> Expr {
    match e {
        Expr::Number(n) => Expr::Number(*n),
        Expr::Text(t) => Expr::Text(t.clone()),
        Expr::Bool(b) => Expr::Bool(*b),
        Expr::Error(e) => Expr::Error(*e),
        Expr::Missing => Expr::Missing,
        Expr::Name(n) => Expr::Name(n.clone()),
        Expr::Struct(s) => Expr::Struct(s.clone()),
        Expr::Ref(r) => {
            if !on_target_same(r, target, same_host) {
                return Expr::Ref(r.clone());
            }
            if let [edit] = edits {
                // A single-cell reference under a column move changes only its column: the scalar
                // path builds no second Reference and copies no sheet name to compare it.
                if let Edit::MoveColumns { from, count, before } = edit
                    && *count != 0
                    && let RefKind::Cell(a) = &r.kind
                {
                    return match move_columns_col(a.col, *from, *count, *before) {
                        Some(col) if col != a.col => {
                            *changed = true;
                            Expr::Ref(Reference { sheet: r.sheet.clone(), kind: RefKind::Cell(Anchor { col, ..*a }) })
                        }
                        Some(_) => Expr::Ref(r.clone()),
                        None => {
                            *changed = true;
                            Expr::Error(CellError::Ref)
                        }
                    };
                }
                return match adjust_ref(r.clone(), edit) {
                    Some(next) => {
                        *changed |= next != *r;
                        Expr::Ref(next)
                    }
                    None => {
                        *changed = true;
                        Expr::Error(CellError::Ref)
                    }
                };
            }
            let mut cur = r.clone();
            let mut moved = false;
            for edit in edits {
                // An earlier edit can have carried the reference to another sheet; the later ones
                // only adjust references their own sheet holds, as a whole-tree pass would.
                if !on_target_same(&cur, target, same_host) {
                    continue;
                }
                let before = cur.clone();
                match adjust_ref(cur, edit) {
                    Some(next) => {
                        moved |= next != before;
                        cur = next;
                    }
                    None => {
                        *changed = true;
                        return Expr::Error(CellError::Ref);
                    }
                }
            }
            *changed |= moved;
            Expr::Ref(cur)
        }
        Expr::Array(rows) => {
            Expr::Array(rows.iter().map(|row| row.iter().map(|x| clone_adjusted(x, target, same_host, edits, changed)).collect()).collect())
        }
        Expr::Unary(op, inner) => Expr::Unary(*op, Box::new(clone_adjusted(inner, target, same_host, edits, changed))),
        Expr::Paren(inner) => Expr::Paren(Box::new(clone_adjusted(inner, target, same_host, edits, changed))),
        Expr::Call(name, args) => Expr::Call(name.clone(), args.iter().map(|x| clone_adjusted(x, target, same_host, edits, changed)).collect()),
        Expr::Invoke(callee, args) => Expr::Invoke(
            Box::new(clone_adjusted(callee, target, same_host, edits, changed)),
            args.iter().map(|x| clone_adjusted(x, target, same_host, edits, changed)).collect(),
        ),
        Expr::Binary(op, a, b) => {
            let a = clone_adjusted(a, target, same_host, edits, changed);
            let b = clone_adjusted(b, target, same_host, edits, changed);
            Expr::Binary(*op, Box::new(a), Box::new(b))
        }
    }
}

/// New position of an index after an insert (`None` never) or delete (`None` = deleted).
///
/// Public so that a dependency graph can follow the same edit as the formulas: a graph that maps
/// its keys and precedent ranges through this function no longer has to resolve every formula
/// again after a row or column is inserted or deleted.
pub fn map_index(v: u32, at: u32, count: u32, insert: bool, max: u32) -> Option<u32> {
    if insert {
        if v >= at {
            let n = v as u64 + count as u64;
            if n >= max as u64 { None } else { Some(n as u32) }
        } else {
            Some(v)
        }
    } else if v < at {
        Some(v)
    } else if v >= at.saturating_add(count) {
        Some(v - count)
    } else {
        None
    }
}

/// Adjusts a span `[lo, hi]` (inclusive) on one axis. Public for the same reason as
/// [`map_index`]: a graph patch maps a precedent range exactly as the formula's reference moved.
pub fn map_span(lo: u32, hi: u32, at: u32, count: u32, insert: bool, max: u32) -> Option<(u32, u32)> {
    if insert {
        let lo2 = if lo >= at { lo as u64 + count as u64 } else { lo as u64 };
        let hi2 = if hi >= at { hi as u64 + count as u64 } else { hi as u64 };
        // Whole-sheet spans (e.g. A:A) stay whole.
        let hi2 = hi2.min(max as u64 - 1);
        if lo2 > hi2 {
            return None;
        }
        Some((lo2 as u32, hi2 as u32))
    } else {
        let end = at.saturating_add(count); // exclusive
        if lo >= at && hi < end {
            return None; // fully deleted
        }
        let lo2 = if lo < at {
            lo
        } else if lo >= end {
            lo - count
        } else {
            at
        };
        let hi2 = if hi < at {
            hi
        } else if hi >= end {
            hi - count
        } else {
            at.saturating_sub(1)
        };
        Some((lo2, hi2.max(lo2)))
    }
}

/// Where a single column goes under [`Edit::MoveColumns`]: the three steps the general path
/// applies to a reference (make room at `before`, move the block from `from` before `before`,
/// close the hole) net out to this scalar mapping. `None` when the column is pushed off the
/// sheet or deleted (a `#REF!` result).
fn move_columns_col(c: u32, from: u32, count: u32, before: u32) -> Option<u32> {
    let inserted = map_index(c, before, count, true, MAX_COLS)?;
    let moved_from = if before <= from { from.saturating_add(count) } else { from };
    let end = moved_from.saturating_add(count).saturating_sub(1);
    let moved = if inserted >= moved_from && inserted <= end {
        let to = before as i64 + (inserted as i64 - moved_from as i64);
        if !(0..MAX_COLS as i64).contains(&to) {
            return None;
        }
        to as u32
    } else {
        inserted
    };
    map_index(moved, moved_from, count, false, MAX_COLS)
}

fn adjust_ref(r: Reference, edit: &Edit) -> Option<Reference> {
    match edit {
        Edit::Insert { axis, at, count } | Edit::Delete { axis, at, count } => {
            let insert = matches!(edit, Edit::Insert { .. });
            let kind = match (&r.kind, axis) {
                (RefKind::Cell(a), Axis::Rows) => RefKind::Cell(Anchor { row: map_index(a.row, *at, *count, insert, MAX_ROWS)?, ..*a }),
                (RefKind::Cell(a), Axis::Cols) => RefKind::Cell(Anchor { col: map_index(a.col, *at, *count, insert, MAX_COLS)?, ..*a }),
                (RefKind::Range(a, b), Axis::Rows) => {
                    let (lo, hi) = map_span(a.row.min(b.row), a.row.max(b.row), *at, *count, insert, MAX_ROWS)?;
                    RefKind::Range(Anchor { row: lo, ..*a }, Anchor { row: hi, ..*b })
                }
                (RefKind::Range(a, b), Axis::Cols) => {
                    let (lo, hi) = map_span(a.col.min(b.col), a.col.max(b.col), *at, *count, insert, MAX_COLS)?;
                    RefKind::Range(Anchor { col: lo, ..*a }, Anchor { col: hi, ..*b })
                }
                (RefKind::Rows(r0, a0, r1, a1), Axis::Rows) => {
                    let (lo, hi) = map_span(*r0.min(r1), *r0.max(r1), *at, *count, insert, MAX_ROWS)?;
                    RefKind::Rows(lo, *a0, hi, *a1)
                }
                (RefKind::Cols(c0, a0, c1, a1), Axis::Cols) => {
                    let (lo, hi) = map_span(*c0.min(c1), *c0.max(c1), *at, *count, insert, MAX_COLS)?;
                    RefKind::Cols(lo, *a0, hi, *a1)
                }
                (k, _) => k.clone(),
            };
            Some(Reference { sheet: r.sheet, kind })
        }
        Edit::InsertCells { axis, range } | Edit::DeleteCells { axis, range } => {
            // Like inserting/deleting lines, for references that lie within the shifted
            // columns (rows); Excel leaves references reaching outside them as they are.
            let span = r.range();
            let (inside, at, count) = match axis {
                Axis::Rows => (range.start.col <= span.start.col && span.end.col <= range.end.col, range.start.row, range.height()),
                Axis::Cols => (range.start.row <= span.start.row && span.end.row <= range.end.row, range.start.col, range.width()),
            };
            if !inside {
                return Some(r);
            }
            let axis = *axis;
            let lines = if matches!(edit, Edit::InsertCells { .. }) { Edit::Insert { axis, at, count } } else { Edit::Delete { axis, at, count } };
            adjust_ref(r, &lines)
        }
        Edit::Move { from, to_row, to_col } => {
            let dr = *to_row as i64 - from.start.row as i64;
            let dc = *to_col as i64 - from.start.col as i64;
            let range = r.range();
            if !from.contains_range(&range) {
                return Some(r);
            }
            let mv = |a: &Anchor| -> Option<Anchor> {
                let (row, col) = clamp_anchor(a.row as i64 + dr, a.col as i64 + dc)?;
                Some(Anchor { row, col, ..*a })
            };
            let kind = match &r.kind {
                RefKind::Cell(a) => RefKind::Cell(mv(a)?),
                RefKind::Range(a, b) => RefKind::Range(mv(a)?, mv(b)?),
                RefKind::Rows(a, aa, b, ba) => {
                    let dr = *to_row as i64 - from.start.row as i64;
                    RefKind::Rows(shift_line(*a, false, dr, MAX_ROWS)?, *aa, shift_line(*b, false, dr, MAX_ROWS)?, *ba)
                }
                RefKind::Cols(a, aa, b, ba) => {
                    let dc = *to_col as i64 - from.start.col as i64;
                    RefKind::Cols(shift_line(*a, false, dc, MAX_COLS)?, *aa, shift_line(*b, false, dc, MAX_COLS)?, *ba)
                }
            };
            Some(Reference { sheet: r.sheet, kind })
        }
        Edit::MoveToSheet { from, to_sheet, to_row, to_col } => {
            if !from.contains_range(&r.range()) {
                return Some(r);
            }
            let mut moved = adjust_ref(r, &Edit::Move { from: *from, to_row: *to_row, to_col: *to_col })?;
            moved.sheet = SheetSel::Named(to_sheet.clone());
            Some(moved)
        }
        Edit::MoveColumns { from, count, before } => {
            if *count == 0 {
                return Some(r);
            }
            // A single-cell reference moves by the column the three steps put it at; the scalar
            // path skips the intermediate references and ranges the general one builds.
            if let RefKind::Cell(a) = &r.kind
                && a.row < MAX_ROWS
            {
                let col = move_columns_col(a.col, *from, *count, *before)?;
                return Some(if col == a.col { r } else { Reference { sheet: r.sheet, kind: RefKind::Cell(Anchor { col, ..*a }) } });
            }
            // The command makes room at `before`, moves the block standing at `from` into it and
            // closes the hole it left; references follow the same three steps, in that order.
            let inserted = adjust_ref(r, &Edit::Insert { axis: Axis::Cols, at: *before, count: *count })?;
            let moved_from = if *before <= *from { from.saturating_add(*count) } else { *from };
            let end = moved_from.saturating_add(*count).saturating_sub(1);
            let moved = adjust_ref(inserted, &Edit::Move { from: RangeRef::cols(moved_from, end), to_row: 0, to_col: *before })?;
            adjust_ref(moved, &Edit::Delete { axis: Axis::Cols, at: moved_from, count: *count })
        }
    }
}

/// Renames sheet references `old` → `new`.
pub fn rename_sheet(e: Expr, old: &str, new: &str) -> Expr {
    e.map(&mut |x| match x {
        Expr::Ref(mut r) => {
            match &mut r.sheet {
                SheetSel::Named(n) if n.eq_ignore_ascii_case(old) => *n = new.to_string(),
                SheetSel::Span(span) => {
                    let (a, b) = &mut **span;
                    if a.eq_ignore_ascii_case(old) {
                        *a = new.to_string();
                    }
                    if b.eq_ignore_ascii_case(old) {
                        *b = new.to_string();
                    }
                }
                _ => {}
            }
            Expr::Ref(r)
        }
        // Sheet-qualified defined name `Old!MyName` is stored as one string, with the bare sheet name as the parser
        // stores it (the printer adds the quotes).
        // A sheet name may itself hold a '!', so the name splits at its last one.
        Expr::Name(n) => match n.rsplit_once('!') {
            Some((sheet, rest)) if sheet.eq_ignore_ascii_case(old) => Expr::Name(format!("{new}!{rest}")),
            _ => Expr::Name(n),
        },
        other => other,
    })
}

/// References to a deleted sheet become `#REF!`. `order` lists the sheet names (before the deletion) in tab order:
/// a 3-D span that loses an end sheet shrinks to the neighbouring surviving sheet, as in Excel.
pub fn delete_sheet(e: Expr, name: &str, order: &[String]) -> Expr {
    let pos = |n: &str| order.iter().position(|o| o.eq_ignore_ascii_case(n));
    e.map(&mut |x| match x {
        Expr::Ref(r) if r.sheet_name().is_some_and(|n| n.eq_ignore_ascii_case(name)) => Expr::Error(CellError::Ref),
        Expr::Ref(mut r) => {
            if let SheetSel::Span(span) = &r.sheet
                && let (a, b) = &**span
                && (a.eq_ignore_ascii_case(name) || b.eq_ignore_ascii_case(name))
            {
                let (Some(ia), Some(ib)) = (pos(a), pos(b)) else { return Expr::Ref(r) };
                if ia == ib {
                    return Expr::Error(CellError::Ref);
                }
                // The deleted end moves one sheet towards the other end; the span keeps its direction.
                let inward = |from: usize, to: usize| order.get(if from < to { from + 1 } else { from.saturating_sub(1) });
                let (na, nb) = if a.eq_ignore_ascii_case(name) { (inward(ia, ib), order.get(ib)) } else { (order.get(ia), inward(ib, ia)) };
                let (Some(na), Some(nb)) = (na, nb) else { return Expr::Error(CellError::Ref) };
                r.sheet = if na.eq_ignore_ascii_case(nb) { SheetSel::Named(na.clone()) } else { SheetSel::Span(Box::new((na.clone(), nb.clone()))) };
            }
            Expr::Ref(r)
        }
        other => other,
    })
}
