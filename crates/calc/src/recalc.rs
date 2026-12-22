//! Dependency graph and recalculation.
//!
//! The graph maps every formula cell to its static precedents (resolved areas). A reverse index
//! answers "which formulas read this cell?": single-cell precedents in a hash map, ranges as row
//! intervals per column (wide ranges per sheet), each an interval index so a lookup costs
//! O(log n + matches) however many ranges share the column. After an edit, the dirty set is the
//! transitive closure of dependents; it is evaluated in topological order, with on-demand
//! evaluation as a safety net for dynamic references. Cycles produce `#CIRC!` unless iterative
//! calculation is on: then a formula read while it is being evaluated gives its previous value,
//! and the formulas that read one are evaluated again until the loop settles
//! (`PassHost::iterate_loops`).

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use gridcraft_core::{Array, CellError, CellRef, RangeRef, Value};
use gridcraft_formula::Expr;
use gridcraft_formula::adjust::Axis;
use gridcraft_model::{CalcMode, Formula, Workbook};

use crate::eval::{Area, Evaluator, Host, NameCache, precedents_with_volatile, stack_position};
use crate::spill_index::{SpillIndex, indexing_pays};

/// Changed cells (in one `cells_changed`) from which a sheet's spill areas may be indexed.
const INDEX_SPILLS_FROM: usize = 16;

/// Whether a sheet's spill areas are indexed for a batch of `batch` changed cells of which
/// `on_sheet` are on that sheet: the batch must be a paste, and registering the areas must cost
/// less than walking them once for each of the sheet's own changed cells.
fn index_spills<'a>(batch: usize, on_sheet: usize, areas: impl ExactSizeIterator<Item = &'a RangeRef>) -> bool {
    batch > INDEX_SPILLS_FROM && areas.len() > 0 && indexing_pays(areas, on_sheet)
}

mod graph;
mod pass_host;
mod saved_formulas;

#[cfg(test)]
use graph::Intervals;
use graph::{Areas, HashMap, HashSet, Node, Shift, Taken, map_block};
pub use graph::{FxHasher, Graph, Key};
use pass_host::{PassHost, spills_as_before};
use saved_formulas::SavedFormula;
pub use saved_formulas::SavedFormulaReason;

/// A structural edit the caller has already applied to the workbook, as recalculation sees it: it
/// says where the cells went, not how they were moved.
///
/// [`Calc::restructure`] follows one of these instead of resolving every formula again. An adapter
/// hands one over after it has moved the cells and rewritten the references, and keeps
/// [`Calc::recalc_all`] for what the patch does not cover: a snapshot, a document that arrived
/// uncalculated, a sheet whose spill areas the edit would move.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Edit {
    /// `count` lines of `axis` inserted before `at`, or deleted from `at`, on `sheet`.
    Lines { sheet: usize, axis: Axis, at: u32, count: u32, insert: bool },
    /// Several line areas of one `axis` on `sheet`, applied in the order listed: `count` lines
    /// inserted before `at`, or deleted from it. A multi-area delete names its areas from the last
    /// line to the first, the order the command applies them in, so each `at` is read in the
    /// coordinates the area before it left.
    LineAreas { sheet: usize, axis: Axis, areas: Vec<(u32, u32)>, insert: bool },
    /// `count` columns of `sheet` taken from `from` and laid down at `to`: the columns between
    /// them shift by the block's width, the way a move-columns command permutes the sheet.
    MoveColumns { sheet: usize, from: u32, count: u32, to: u32 },
    /// A sheet added at the end of the sheet list.
    SheetAdded,
    /// The sheet that was at `index` deleted.
    SheetRemoved { index: usize },
    /// The sheet at `from` moved so that it now sits at `to`.
    SheetMoved { from: usize, to: usize },
}

/// One line edit as [`Calc::line_rewrite_plan`] reads it: `count` lines of one axis inserted
/// before `at`, or deleted from it. Several are applied in the order they are listed — the same
/// order [`Workbook::rewrite_refs_many`] applies them in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LineEdit {
    pub at: u32,
    pub count: u32,
    pub insert: bool,
}

/// The cells a line edit at `at` can move: the sheet from that line on, one axis.
fn half_plane(axis: Axis, at: u32) -> RangeRef {
    match axis {
        Axis::Rows => RangeRef::rows(at, gridcraft_core::MAX_ROWS - 1),
        Axis::Cols => RangeRef::cols(at, gridcraft_core::MAX_COLS - 1),
    }
}

/// Where sheet `i` sits after the sheet at `from` moved to `to`.
fn sheet_after_move(i: usize, from: usize, to: usize) -> usize {
    if i == from {
        to
    } else if from < to && i > from && i <= to {
        i - 1
    } else if to < from && i >= to && i < from {
        i + 1
    } else {
        i
    }
}

/// The graph node the cell at `key` has in `wb` now: its precedent areas, or none when the cell
/// holds neither a formula nor Python code any more.
fn node_at(wb: &Workbook, (si, c): Key) -> Option<(Node, bool)> {
    let cell = wb.sheet(si)?.cell(c)?;
    if let Some(formula) = &cell.formula {
        let (areas, dynamic, volatile, positioned) = formula.with_expr(|e| {
            let (areas, dynamic, volatile) = precedents_with_volatile(wb, si, e, &mut NameCache::default());
            (areas, dynamic, volatile, crate::eval::position_dependent(e))
        })?;
        return Some((Node::new(areas.into(), dynamic, volatile), positioned));
    }
    cell.py.is_some().then_some((Node::new(Areas::default(), false, false), false))
}

/// `cell` as `lines` carry a cell of the edited sheet: each edit moves the index on `axis`, and a
/// cell one of them deletes has no place left.
fn carry(cell: CellRef, axis: Axis, lines: &[LineEdit], max: u32) -> Option<CellRef> {
    let mut at = cell;
    for line in lines {
        let index = match axis {
            Axis::Rows => at.row,
            Axis::Cols => at.col,
        };
        let moved = gridcraft_formula::adjust::map_index(index, line.at, line.count, line.insert, max)?;
        at = match axis {
            Axis::Rows => CellRef { row: moved, ..at },
            Axis::Cols => CellRef { col: moved, ..at },
        };
    }
    Some(at)
}

/// Calculation state kept beside a workbook.
#[derive(Clone, Debug)]
pub struct Calc {
    pub graph: Graph,
    rng: u64,
    /// Fixed "now" for deterministic tests; `None` = system clock.
    pub fixed_now: Option<f64>,
    /// Whether a full pass keeps the cached result (and spill) of a volatile formula instead of
    /// evaluating it again. The collaboration document sets this: a snapshot, a commit and a
    /// structural pass keep the value the ordered set carried, so every replica agrees on it.
    pub preserve_volatile: bool,
    /// Cells whose formulas have errors from cycles.
    pub circular: Vec<Key>,
    pub last_recalc_cells: usize,
    /// Which anchors held a spill when the current calculation started (see [`Standing`]).
    standing: Standing,
    /// The cells whose value is `#SPILL!`, kept so that finding the formulas an emptied cell or a
    /// freed spill area may unblock doesn't walk every formula or window of cells. Filled in
    /// `rebuild`, kept up to date by `cells_changed` and by the write-back of a run; an entry is
    /// always checked against the workbook before it is used.
    spill_errors: SpillErrors,
    /// Areas the formulas of the graph hold from names, so the budget on them holds across edits
    /// as well as within one build (see [`NameCache`]), and what each formula holding some was
    /// charged, given back when the formula is resolved again or removed.
    name_areas: usize,
    name_charges: HashMap<Key, usize>,
    /// The workbook's iterative calculation setting the graph was built for: while it is on, a
    /// formula holding a name is dynamic (see `precedents`). [`Calc::cells_changed`] and
    /// [`Calc::resolve_again`] build the graph again first when the workbook's setting differs.
    iterative: bool,
    saved_formulas: HashMap<Key, SavedFormula>,
}

/// Who gets the cells when two arrays want the same ones. Excel (measured by a reviewer on
/// PR #2483) lets the spill that already exists keep its cells, whichever anchor comes first;
/// the other formula shows `#SPILL!`, and clearing the winner lets it spill. The rule here, for
/// each cell both want:
///
/// 1. the anchor whose spill held that cell before this calculation keeps it, so an array that
///    grows into another's area is `#SPILL!` even when it held a spill of its own;
/// 2. otherwise an anchor that held a spill before this calculation outranks one that did not;
/// 3. otherwise the anchor first in reading order (row, then column) wins.
///
/// Rule 3 alone decides when nothing is remembered, so the result never depends on hash order
/// or evaluation order. A full recalculation remembers the layout the sheet held before it
/// started, so it agrees with the incremental one; a workbook that is calculated for the first
/// time has no such layout (rule 3 only). The xlsx reader restores the area each dynamic array
/// was saved spilling over, so a workbook opened from a file keeps the layout it was saved with.
#[derive(Clone, Debug, Default)]
struct Standing {
    /// `true`: `keys` are the anchors that held a spill (full recalculation, which lays every
    /// spill out afresh). `false`: `keys` are the formulas that held none (incremental).
    held: bool,
    keys: HashSet<Key>,
    /// The area each anchor that held a spill filled before this calculation, for the anchors the
    /// calculation lays out again (full: all of them; incremental: the formulas it recalculates).
    /// Any other anchor still fills the area the sheet shows.
    areas: HashMap<Key, RangeRef>,
}

impl Standing {
    fn had_spill(&self, k: Key) -> bool {
        self.keys.contains(&k) == self.held
    }

    /// Whether `a` takes cells from `b` when both want them and neither held them (rules 2, 3).
    fn outranks(&self, a: Key, b: Key) -> bool {
        match (self.had_spill(a), self.had_spill(b)) {
            (true, false) => true,
            (false, true) => false,
            _ => (a.1.row, a.1.col) < (b.1.row, b.1.col),
        }
    }

    /// Whether `k`'s spill held `cell` before this calculation; `now` is the area the sheet
    /// shows for `k`.
    fn held_cell(&self, k: Key, now: Option<RangeRef>, cell: CellRef) -> bool {
        self.had_spill(k) && self.areas.get(&k).copied().or(now).is_some_and(|r| r.contains(cell))
    }

    /// Whether `a` takes `cell` from `b` when both want it (rule 1, then [`Self::outranks`]). Each
    /// anchor comes with the area the sheet shows for it.
    fn outranks_at(&self, (a, a_now): (Key, Option<RangeRef>), (b, b_now): (Key, Option<RangeRef>), cell: CellRef) -> bool {
        match (self.held_cell(a, a_now, cell), self.held_cell(b, b_now, cell)) {
            (true, false) => true,
            (false, true) => false,
            _ => self.outranks(a, b),
        }
    }
}

/// A set of cells by row, each row's columns in their own set: a window of rows and columns is
/// found by one column range per row that has an entry, so the cost follows the cells in the
/// window, not those to the side of it in the same rows.
#[derive(Clone, Debug, Default)]
struct SpillErrors {
    rows: BTreeMap<(usize, u32), BTreeSet<u32>>,
}

impl SpillErrors {
    fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }

    fn clear(&mut self) {
        self.rows.clear();
    }

    fn insert(&mut self, (sheet, c): Key) {
        self.rows.entry((sheet, c.row)).or_default().insert(c.col);
    }

    fn remove(&mut self, (sheet, c): &Key) {
        if let Some(cols) = self.rows.get_mut(&(*sheet, c.row)) {
            cols.remove(&c.col);
            if cols.is_empty() {
                self.rows.remove(&(*sheet, c.row));
            }
        }
    }

    /// The cells of `sheet` in `rows` x `cols` (both inclusive), in row-major order.
    fn range(&self, sheet: usize, rows: (u32, u32), cols: (u32, u32)) -> impl Iterator<Item = CellRef> + '_ {
        self.rows
            .range((sheet, rows.0)..=(sheet, rows.1))
            .flat_map(move |(&(_, row), set)| set.range(cols.0..=cols.1).map(move |&col| CellRef::new(row, col)))
    }
}

impl Default for Calc {
    fn default() -> Self {
        Calc {
            graph: Graph::default(),
            rng: 0x9E37_79B9_7F4A_7C15,
            fixed_now: None,
            preserve_volatile: false,
            circular: vec![],
            last_recalc_cells: 0,
            standing: Standing::default(),
            spill_errors: SpillErrors::default(),
            name_areas: 0,
            name_charges: HashMap::default(),
            iterative: false,
            saved_formulas: HashMap::default(),
        }
    }
}

/// Pops one finished component off Tarjan's stack, labelling its nodes with `comp_index`. The
/// component is everything up to and including `root`.
fn pop_component(stack: &mut Vec<usize>, on_stack: &mut [bool], comp: &mut [usize], comp_index: usize, root: usize) {
    while let Some(w) = stack.pop() {
        on_stack[w] = false;
        comp[w] = comp_index;
        if w == root {
            break;
        }
    }
}

/// Strongly connected components of a graph given as adjacency lists (Tarjan, iterative): each
/// node's component index, and the number of nodes in each component.
fn components(edges: &[Vec<usize>]) -> (Vec<usize>, Vec<usize>) {
    let n = edges.len();
    let (mut low, mut num) = (vec![0usize; n], vec![usize::MAX; n]);
    let (mut on_stack, mut stack, mut comp) = (vec![false; n], Vec::new(), vec![usize::MAX; n]);
    let (mut next, mut comps) = (0usize, 0usize);
    for root in 0..n {
        if num[root] != usize::MAX {
            continue;
        }
        let mut call: Vec<(usize, usize)> = vec![(root, 0)];
        num[root] = next;
        low[root] = next;
        next += 1;
        stack.push(root);
        on_stack[root] = true;
        while let Some(top) = call.last_mut() {
            let v = top.0;
            if let Some(&w) = edges.get(v).and_then(|e| e.get(top.1)) {
                top.1 += 1;
                if num[w] == usize::MAX {
                    num[w] = next;
                    low[w] = next;
                    next += 1;
                    stack.push(w);
                    on_stack[w] = true;
                    call.push((w, 0));
                } else if on_stack[w] {
                    low[v] = low[v].min(num[w]);
                }
                continue;
            }
            call.pop();
            if let Some(&(u, _)) = call.last() {
                low[u] = low[u].min(low[v]);
            }
            if low[v] == num[v] {
                pop_component(&mut stack, &mut on_stack, &mut comp, comps, v);
                comps += 1;
            }
        }
    }
    let mut size = vec![0usize; comps];
    for &c in &comp {
        if let Some(s) = size.get_mut(c) {
            *s += 1;
        }
    }
    (comp, size)
}

impl Calc {
    pub fn new() -> Self {
        Self::default()
    }

    /// Runs the next pass with the ordered set's clock and RNG stream: the author, the relay and
    /// every receiver seed the same pass from the same pre-state, so volatile results agree.
    pub fn seed_recalc(&mut self, seed: u64, now: f64) {
        self.rng = seed;
        self.fixed_now = Some(now);
    }

    /// Ends a seeded pass: later work that is not part of the set reads the system clock again.
    pub fn end_recalc(&mut self) {
        self.fixed_now = None;
    }

    /// The formula cells whose graph nodes call a volatile function: their cached results are the
    /// ones a commit carries beside its bytes so a joiner does not draw them again.
    pub fn volatile_cells(&self) -> Vec<Key> {
        self.graph.nodes.keys_where(|_, node| node.volatile)
    }

    /// Recalculates a loaded workbook while keeping saved scalar results for cells that
    /// need an unavailable external workbook or function. Call before normal calculation
    /// can overwrite the saved results. Returns each retained cell and the reason.
    /// A saved result remains an alternative for the original formula at its original
    /// cell until that formula is replaced. A reachable unavailable error can select it
    /// again after a successful calculation. Legacy arrays and saved spills calculate normally.
    pub fn recalc_all_with_saved_unavailable(&mut self, wb: &mut Workbook) -> Vec<(Key, SavedFormulaReason)> {
        self.saved_formulas.clear();
        let mut retained = HashMap::default();
        for (sheet, sh) in wb.sheets.iter().enumerate() {
            for (at, cell) in sh.cells.iter() {
                if let Some(saved) = SavedFormula::capture(wb, sheet, at, cell) {
                    if saved.unparsed_external {
                        retained.insert((sheet, at), SavedFormulaReason::ExternalWorkbook);
                    }
                    self.saved_formulas.insert((sheet, at), saved);
                }
            }
        }
        self.recalc_all_recording(wb, Some(&mut retained));
        let mut retained: Vec<_> = retained.into_iter().collect();
        retained.sort_by_key(|&((sheet, at), _)| (sheet, at.row, at.col));
        retained
    }

    fn now(&self) -> f64 {
        if let Some(n) = self.fixed_now {
            return n;
        }
        now_serial()
    }

    /// Rebuilds the graph from scratch.
    pub fn rebuild(&mut self, wb: &Workbook) {
        self.saved_formulas.retain(|&key, saved| saved.same_formula(wb, key));
        self.graph = Graph::default();
        self.iterative = wb.calc.iterative;
        let mut circ = Vec::new();
        self.spill_errors.clear();
        let mut names = NameCache::default();
        self.name_charges.clear();
        for (si, sheet) in wb.sheets.iter().enumerate() {
            for (c, cell) in sheet.cells.iter() {
                if cell.value == Value::Error(CellError::Spill) {
                    self.spill_errors.insert((si, c));
                }
                if let Some((areas, dynamic, volatile, positioned)) = self.resolve_charged(&mut names, wb, (si, c), cell.formula.as_deref()) {
                    self.graph.insert((si, c), Node::new(areas.into(), dynamic, volatile));
                    self.graph.set_positioned((si, c), positioned);
                    if cell.value == Value::Error(CellError::Circ) {
                        circ.push((si, c));
                    }
                } else if cell.py.is_some() {
                    // A Python cell lays out its kept result, so it is calculated like a formula
                    // that reads nothing: its spill is blocked and unblocked like a formula's.
                    self.graph.insert((si, c), Node::new(Areas::default(), false, false));
                }
            }
        }
        self.graph.settle();
        self.name_areas = names.stored();
        self.circular = if wb.calc.iterative { Vec::new() } else { self.loops_among(&circ) };
    }

    /// Gives back to `names` what the formulas at `keys` were charged, each key once: a batch does
    /// this for all its cells before it resolves any, so whether a new reader fits within the budget
    /// doesn't depend on whether a cell it replaces comes before or after it.
    fn give_back_charges(&mut self, names: &mut NameCache, keys: &[Key]) {
        if self.name_charges.is_empty() {
            return;
        }
        for k in keys {
            if let Some(old) = self.name_charges.remove(k) {
                names.give_back(old);
            }
        }
    }

    /// Resolves the precedents of the formula at `k` (none when `formula` is `None` or doesn't
    /// parse) against `names`, giving back what the cell was charged before (a key met twice in one
    /// batch) and recording what it is charged now, so the running total in `names` stays the sum
    /// of the charges in `name_charges`.
    fn resolve_charged(&mut self, names: &mut NameCache, wb: &Workbook, k: Key, formula: Option<&Formula>) -> Option<(Vec<Area>, bool, bool, bool)> {
        // Most workbooks charge no formula: then nothing is looked up.
        if !self.name_charges.is_empty()
            && let Some(old) = self.name_charges.remove(&k)
        {
            names.give_back(old);
        }
        let before = names.stored();
        let resolved = formula.and_then(|f| {
            f.with_expr(|e| {
                let (areas, dynamic, volatile) = precedents_with_volatile(wb, k.0, e, names);
                (areas, dynamic, volatile, crate::eval::position_dependent(e))
            })
        })?;
        let charge = names.stored().saturating_sub(before);
        if charge > 0 {
            self.name_charges.insert(k, charge);
        }
        Some(resolved)
    }

    /// The circular references of a rebuilt workbook (after undo, redo or a rollback, which put
    /// back cells without calculating them), from the formulas whose cached value is `#CIRC!`:
    /// the listed cells still on a loop, and one cell of each loop none of them is on.
    fn loops_among(&self, circ: &[Key]) -> Vec<Key> {
        if circ.is_empty() {
            return Vec::new();
        }
        let n = circ.len();
        let index: HashMap<Key, usize> = circ.iter().enumerate().map(|(i, k)| (*k, i)).collect();
        // Edges from a cell to the `#CIRC!` formulas that read it; loops are the same either way.
        let mut deps = Vec::new();
        let edges: Vec<Vec<usize>> = circ
            .iter()
            .map(|k| {
                deps.clear();
                self.graph.dependents(k.0, k.1, &mut deps);
                let mut e: Vec<usize> = deps.iter().filter_map(|d| index.get(d).copied()).collect();
                e.sort_unstable();
                e.dedup();
                e
            })
            .collect();
        // Loop members: nodes in a component of more than one, or with an edge to themselves.
        let (comp, size) = components(&edges);
        let on_loop = |i: usize| comp.get(i).and_then(|c| size.get(*c)).is_some_and(|s| *s > 1) || edges.get(i).is_some_and(|e| e.contains(&i));
        // A formula with dynamic references (INDIRECT, OFFSET) may close a loop the graph can't see.
        let mut out: Vec<Key> =
            self.circular.iter().copied().filter(|k| index.get(k).is_some_and(|&i| on_loop(i) || self.graph.dynamic.contains(k))).collect();
        let mut covered: HashSet<usize> = out.iter().filter_map(|k| index.get(k)).filter_map(|&i| comp.get(i).copied()).collect();
        let mut order: Vec<usize> = (0..n).collect();
        order.sort_by_key(|&i| circ.get(i).map(|(s, c)| (*s, c.row, c.col)));
        for i in order {
            if let (Some(&c), Some(&k)) = (comp.get(i), circ.get(i))
                && on_loop(i)
                && covered.insert(c)
            {
                out.push(k);
            }
        }
        out
    }

    /// The cells of `sheet` in `rows` x `cols` (inclusive, `cols` a lower and an upper column) that
    /// show `#SPILL!`, in row-major order.
    fn spill_errors_in(&self, wb: &Workbook, sheet: usize, rows: (u32, u32), cols: (u32, u32)) -> Vec<CellRef> {
        let Some(sh) = wb.sheet(sheet) else { return Vec::new() };
        self.spill_errors.range(sheet, rows, cols).filter(|c| sh.cells.get(*c).is_some_and(|x| x.value == Value::Error(CellError::Spill))).collect()
    }

    /// The formulas showing `#SPILL!` on `sheet` at or above and to the left of `end`: what a
    /// cell emptied or a spill area freed there may unblock.
    fn unblock_candidates(&self, wb: &Workbook, sheet: usize, end: CellRef) -> Vec<Key> {
        let cells = self.spill_errors_in(wb, sheet, (0, end.row), (0, end.col));
        cells.into_iter().filter(|c| self.graph.nodes.contains_key(&(sheet, *c))).map(|c| (sheet, c)).collect()
    }

    /// Recalculates every formula (F9 / Ctrl+Alt+F9, and after loading).
    pub fn recalc_all(&mut self, wb: &mut Workbook) {
        self.recalc_all_recording(wb, None);
    }

    fn recalc_all_recording(&mut self, wb: &mut Workbook, retained: Option<&mut HashMap<Key, SavedFormulaReason>>) {
        self.rebuild(wb);
        // With `preserve_volatile`, a volatile formula that already holds a cached result keeps it
        // (and its spill): its value travelled in the ordered set, so a wholesale pass on another
        // replica must not draw a new clock or random number and diverge from it.
        let preserved: HashSet<Key> = if self.preserve_volatile {
            self.graph
                .nodes
                .keys_where(|_, node| node.volatile)
                .into_iter()
                .filter(|k| {
                    let Some(sh) = wb.sheet(k.0) else { return false };
                    let Some(cell) = sh.cell(k.1) else { return false };
                    if cell.value == Value::Empty {
                        return false;
                    }
                    // A spill anchor keeps its result only when its spilled cells are still there
                    // (a snapshot or an image carries them); a workbook read from `.xlsx` dropped
                    // them, so the formula has to lay its spill out again.
                    sh.spill_ranges.get(&k.1).is_none_or(|range| range.iter().filter(|c| *c != k.1).all(|c| sh.spill.contains_key(&c)))
                })
                .collect()
        } else {
            HashSet::default()
        };
        struct SavedSpill {
            sheet: usize,
            anchor: CellRef,
            range: RangeRef,
            cells: Vec<(CellRef, Value)>,
        }
        let saved_spills: Vec<SavedSpill> = preserved
            .iter()
            .filter_map(|&(si, anchor)| {
                let sh = wb.sheet(si)?;
                let range = sh.spill_ranges.get(&anchor).copied()?;
                let cells: Vec<(CellRef, Value)> =
                    range.iter().filter(|c| *c != anchor).filter_map(|c| sh.spill.get(&c).cloned().map(|v| (c, v))).collect();
                Some(SavedSpill { sheet: si, anchor, range, cells })
            })
            .collect();
        // The layout the sheets hold now decides who keeps cells two arrays both want.
        // (A Python cell that holds a spill counts too, as it does in the incremental pass.)
        let mut areas: HashMap<Key, RangeRef> = HashMap::default();
        for i in 0..wb.sheets.len() {
            if let Some(sh) = wb.sheet(i) {
                areas.extend(
                    sh.spill_ranges
                        .iter()
                        .filter(|(a, _)| sh.cell(**a).is_some_and(|c| c.formula.is_some() || c.py.is_some()))
                        .map(|(a, r)| ((i, *a), *r)),
                );
            }
        }
        let held = areas.keys().copied().collect();
        // Spills are laid out again from the formulas where they are now (a structural edit moves
        // or deletes the formulas, not the values they spilled).
        for i in 0..wb.sheets.len() {
            if wb.sheet(i).is_some_and(|s| !s.spill_ranges.is_empty() || !s.spill.is_empty())
                && let Some(sh) = wb.sheet_mut(i)
            {
                sh.spill.clear();
                sh.spill_ranges.clear();
            }
        }
        for saved in saved_spills {
            if let Some(sh) = wb.sheet_mut(saved.sheet) {
                sh.spill_ranges.insert(saved.anchor, saved.range);
                for (cell, value) in saved.cells {
                    sh.spill.insert(cell, value);
                }
            }
        }
        let all: Vec<Key> = self.graph.nodes.all_keys().into_iter().filter(|k| !preserved.contains(k)).collect();
        self.standing = Standing { held: true, keys: held, areas };
        self.run_and_resolve(wb, all, true, retained);
        self.standing = Standing::default();
    }

    /// Runs a pass ([`Calc::run`]), full or incremental, then resolves the GETPIVOTDATA readers
    /// again if the pass built the value index of some report ([`Calc::resolve_indexed_readers`]).
    fn run_and_resolve(&mut self, wb: &mut Workbook, dirty: Vec<Key>, full: bool, retained: Option<&mut HashMap<Key, SavedFormulaReason>>) {
        let unindexed = Self::unindexed_reports(wb);
        self.run(wb, dirty, full, retained);
        if unindexed > 0 && Self::unindexed_reports(wb) < unindexed {
            self.resolve_indexed_readers(wb);
        }
    }

    /// After a pass that built the value index of some PivotTable report (one read from a
    /// file carries none, and its first GETPIVOTDATA lookup builds it), resolves the dynamic
    /// formulas mentioning GETPIVOTDATA again: the graph was built before the index, while a call
    /// on a plain reference into an unindexed report is dynamic, and with the index set it is a
    /// static reader of the report, as it is in a workbook whose report was refreshed. The values
    /// stay the pass's; only what later edits recalculate changes. A formula whose text only
    /// spells the word is resolved again to what it was.
    ///
    /// Cost: a look at the text of each dynamic formula, and a resolution of each one mentioning
    /// GETPIVOTDATA, once per pass that built an index.
    fn resolve_indexed_readers(&mut self, wb: &Workbook) {
        let readers: Vec<Key> = self
            .graph
            .dynamic
            .iter()
            .copied()
            .filter(|k| {
                wb.sheet(k.0)
                    .and_then(|s| s.cell(k.1))
                    .and_then(|c| c.formula.as_ref())
                    .is_some_and(|f| f.text.to_ascii_uppercase().contains("GETPIVOTDATA"))
            })
            .collect();
        if !readers.is_empty() {
            self.resolve_again(wb, &readers);
        }
    }

    /// The PivotTable reports of `wb` with a range and no value index yet: each builds its index
    /// at its first GETPIVOTDATA lookup ([`Calc::resolve_indexed_readers`]).
    fn unindexed_reports(wb: &Workbook) -> usize {
        wb.sheets.iter().flat_map(|s| &s.pivots).filter(|p| p.last_range.is_some() && p.data_index.cells().is_none()).count()
    }

    /// Resolves the precedents of the formulas at `keys` again from the workbook's current defined
    /// names, as [`Calc::cells_changed`] does, without calculating anything: for formulas whose
    /// names were rewritten in manual mode, whose values wait for the next calculation while Trace
    /// Precedents and the what-if trials read the graph at once. A formula that doesn't parse
    /// leaves the graph, as [`Calc::rebuild`] leaves it out; a cell without a formula is skipped.
    pub fn resolve_again(&mut self, wb: &Workbook, keys: &[Key]) {
        self.rebuild_for_iteration(wb);
        let mut names = NameCache::with_stored(self.name_areas);
        self.give_back_charges(&mut names, keys);
        for &k in keys {
            let Some(f) = wb.sheet(k.0).and_then(|s| s.cell(k.1)).and_then(|c| c.formula.as_deref()) else { continue };
            match self.resolve_charged(&mut names, wb, k, Some(f)) {
                Some((areas, dynamic, volatile, positioned)) => {
                    self.graph.insert(k, Node::new(areas.into(), dynamic, volatile));
                    self.graph.set_positioned(k, positioned);
                }
                None => self.graph.remove(k),
            }
        }
        self.name_areas = names.stored();
        self.graph.settle();
    }

    /// Builds the graph again when the workbook's iterative calculation setting differs from the
    /// one it was built for (see [`Calc::iterative`]): the setting changed in manual mode, which
    /// calculates nothing, or the graph came with a copy of another workbook.
    fn rebuild_for_iteration(&mut self, wb: &Workbook) {
        if self.iterative != wb.calc.iterative {
            self.rebuild(wb);
        }
    }

    /// Updates the graph for cells whose content changed and recalculates what depends on them.
    pub fn cells_changed(&mut self, wb: &mut Workbook, changed: &[Key]) {
        self.rebuild_for_iteration(wb);
        let mut cleared: Vec<(usize, RangeRef)> = Vec::new();
        // The budget on areas taken from names counts on from what the graph's formulas hold: an
        // edited formula gives its charge back before it is resolved again, so editing or refilling
        // the same readers doesn't spend it. The whole batch gives its charges back first.
        let mut names = NameCache::with_stored(self.name_areas);
        self.give_back_charges(&mut names, changed);
        for &k in changed {
            if let Some(saved) = self.saved_formulas.get(&k) {
                if !saved.same_formula(wb, k) {
                    self.saved_formulas.remove(&k);
                } else if saved.unparsed_external {
                    continue;
                }
            }
            if wb.sheet(k.0).and_then(|s| s.cell(k.1)).is_some_and(|c| c.value == Value::Error(CellError::Spill)) {
                self.spill_errors.insert(k);
            } else {
                self.spill_errors.remove(&k);
            }
            let formula = wb.sheet(k.0).and_then(|s| s.cell(k.1)).and_then(|c| c.formula.as_deref());
            let precedent = self.resolve_charged(&mut names, wb, k, formula);
            let py = wb.sheet(k.0).and_then(|s| s.cell(k.1)).and_then(|c| c.py.as_ref());
            let python = py.is_some();
            // A Python cell whose result (if any) is not an array spills nothing.
            let spills = py.and_then(|p| p.result_value()).is_some_and(|v| matches!(v, Value::Array(_)));
            match precedent {
                Some((areas, dynamic, volatile, positioned)) => {
                    self.graph.insert(k, Node::new(areas.into(), dynamic, volatile));
                    self.graph.set_positioned(k, positioned);
                }
                // See `rebuild`: its spill is laid out again from its result when it is calculated.
                None if python => {
                    self.graph.insert(k, Node::new(Areas::default(), false, false));
                    // New code has no result yet: the spill the cell had (its old result's, or a
                    // formula's) goes, and what read it is recalculated, as for a formula
                    // replaced by a constant.
                    if !spills
                        && let Some(sh) = wb.sheet_mut(k.0)
                        && let Some(r) = sh.spill_ranges.remove(&k.1)
                    {
                        sh.clear_spill(r);
                        cleared.push((k.0, r));
                    }
                }
                None => {
                    self.graph.remove(k);
                    // A formula replaced by a constant (or cleared) takes its spilled values with it.
                    if let Some(sh) = wb.sheet_mut(k.0)
                        && let Some(r) = sh.spill_ranges.remove(&k.1)
                    {
                        for c in r.iter() {
                            sh.spill.remove(&c);
                        }
                        cleared.push((k.0, r));
                    }
                    // A formula that doesn't parse evaluates to #NAME?.
                    if let Some(cell) = wb.sheet_mut(k.0).and_then(|s| s.cells.value_mut(k.1))
                        && cell.formula.is_some()
                    {
                        cell.value = Value::Error(CellError::Name);
                        self.spill_errors.remove(&k);
                    }
                }
            }
        }
        self.name_areas = names.stored();
        self.graph.settle();
        if wb.calc.mode == CalcMode::Manual {
            // Only the edited formulas themselves are evaluated.
            let own: Vec<Key> = changed.iter().copied().filter(|k| self.graph.nodes.contains_key(k)).collect();
            self.run_and_resolve(wb, own, false, None);
            return;
        }
        let mut seeds: Vec<Key> = changed.to_vec();
        let mut emptied: Vec<Key> = Vec::new();
        // Typing into (or clearing) a cell a dynamic array spills over (or would spill over)
        // re-evaluates the anchor, which may now be blocked or unblocked.
        // With many changed cells (a paste) a sheet's spill areas are indexed once instead of being
        // walked for each one, when registering them costs less than walking them would.
        let mut areas = SpillIndex::default();
        let mut strategy: HashMap<usize, bool> = HashMap::default();
        let mut per_sheet: HashMap<usize, usize> = HashMap::default();
        for k in changed {
            *per_sheet.entry(k.0).or_insert(0) += 1;
        }
        let mut at = Vec::new();
        for &k in changed {
            if let Some(sh) = wb.sheet(k.0) {
                let indexed = *strategy.entry(k.0).or_insert_with(|| {
                    let indexed = index_spills(changed.len(), per_sheet[&k.0], sh.spill_ranges.values());
                    if indexed {
                        for (anchor, r) in &sh.spill_ranges {
                            areas.insert_rect((k.0, *anchor), *r, false);
                        }
                    }
                    indexed
                });
                if indexed {
                    // Anchor order, as walking `spill_ranges` gives.
                    areas.meeting(k.0, RangeRef::new(k.1, k.1), &mut at);
                    seeds.extend(at.iter().filter(|a| **a != k.1).map(|a| (k.0, *a)));
                } else {
                    for (anchor, r) in &sh.spill_ranges {
                        if *anchor != k.1 && r.contains(k.1) {
                            seeds.push((k.0, *anchor));
                        }
                    }
                }
                if !self.spill_errors.is_empty() {
                    let (r0, c0) = (k.1.row.saturating_sub(64), k.1.col.saturating_sub(64));
                    seeds.extend(self.spill_errors_in(wb, k.0, (r0, k.1.row), (c0, k.1.col)).into_iter().filter(|c| *c != k.1).map(|c| (k.0, c)));
                }
                if !sh.cells.has(k.1) {
                    match emptied.iter_mut().find(|x| x.0 == k.0) {
                        Some(x) => x.1 = CellRef::new(x.1.row.max(k.1.row), x.1.col.max(k.1.col)),
                        None => emptied.push(k),
                    }
                }
            }
        }
        // So can the area a removed formula spilled over.
        for (si, r) in &cleared {
            match emptied.iter_mut().find(|x| x.0 == *si) {
                Some(x) => x.1 = CellRef::new(x.1.row.max(r.end.row), x.1.col.max(r.end.col)),
                None => emptied.push((*si, r.end)),
            }
        }
        // An emptied cell can unblock an anchor any distance above or to the left of it.
        for (si, end) in emptied {
            seeds.extend(self.unblock_candidates(wb, si, end));
        }
        // Spill areas of changed anchors also change. They stay rectangles: one seed per spilled
        // cell listed the formulas reading the area once per cell.
        let mut areas: Vec<(usize, RangeRef)> = cleared;
        for &k in changed {
            if let Some(r) = wb.sheet(k.0).and_then(|s| s.spill_ranges.get(&k.1)) {
                areas.push((k.0, *r));
            }
        }
        let t0 = prof_now();
        let dirty = self.dirty_closure(wb, &seeds, &areas);
        let t1 = prof_now();
        let n = dirty.len();
        self.run_and_resolve(wb, dirty, false, None);
        if std::env::var_os("GRIDCRAFT_PROFILE").is_some() {
            eprintln!("recalc: {} seeds, closure {} cells {:.1} ms, run {:.1} ms", seeds.len(), n, t1 - t0, prof_now() - t1);
        }
    }

    /// The formula cells a line edit on `sheet` can change the text of: those whose precedents
    /// reach that sheet at or past `at` on `axis`, and every dynamic formula, whose references are
    /// only known while evaluating (the conservative list keeps one whose reference the edit moves
    /// from being left behind). A formula whose references all resolve before `at` keeps its text:
    /// its own cell moves with the edit, nothing it reads does.
    ///
    /// This is what lets [`gridcraft_model::Workbook::rewrite_refs_visiting`] transform only the
    /// formulas an edit reaches instead of parsing every formula in the workbook. The keys are the
    /// graph's, so the caller carries the ones on the edited sheet to where the cells land.
    pub fn formulas_reading_from(&self, sheet: usize, axis: Axis, at: u32) -> Vec<Key> {
        let mut out = Vec::new();
        // Nothing on the sheet reaches the line: only dynamic formulas, whose references are known
        // only while evaluating, can read past it.
        if self.graph.reaches(sheet, axis, at) {
            // The graph's reverse index answers the half-plane directly: every formula with a
            // precedent there, single cells and ranges both, plus every dynamic formula.
            let range = half_plane(axis, at);
            self.graph.dependents_of_range(sheet, range, &mut out);
        }
        out.extend(self.graph.dynamic.iter().copied());
        out.sort_unstable();
        out.dedup();
        out
    }

    /// The cell formulas a set of line edits on `sheet` can change, one sorted list per sheet: what
    /// [`Calc::formulas_reading_from`] answers at the highest line the edits name, with the edited
    /// sheet's keys carried to where the edits land. This is the plan
    /// [`gridcraft_model::Workbook::rewrite_refs_visiting`] and `rewrite_refs_many_visiting` take,
    /// and it is the same answer for the room and for the app's own line commands.
    ///
    /// An edit moves nothing above the line it names, so the reach is the graph's answer at the
    /// highest line; each key is then mapped through the edits in order, and a cell one of them
    /// deletes has no place left and leaves the list. Edits below every formula give empty lists:
    /// the rewrite then reads no cell formula at all.
    pub fn line_rewrite_plan(&self, wb: &Workbook, sheet: usize, axis: Axis, lines: &[LineEdit]) -> Vec<Vec<CellRef>> {
        let mut plan = vec![Vec::new(); wb.sheets.len()];
        let Some(first) = lines.iter().map(|line| line.at).min() else {
            return plan;
        };
        let max = match axis {
            Axis::Rows => gridcraft_core::MAX_ROWS,
            Axis::Cols => gridcraft_core::MAX_COLS,
        };
        // Each key is carried into its sheet's list as the index names it, so the answer is not
        // collected once and walked again.
        let mut carry_into = |(si, cell): Key| {
            let carried = if si == sheet { carry(cell, axis, lines, max) } else { Some(cell) };
            if let Some(cell) = carried
                && let Some(list) = plan.get_mut(si)
            {
                list.push(cell);
            }
        };
        if self.graph.reaches(sheet, axis, first) {
            self.graph.dependents_of_range_with(sheet, half_plane(axis, first), &mut carry_into);
        }
        self.graph.dynamic.iter().copied().for_each(&mut carry_into);
        // The model looks each hint up by its cell, so the list is kept sorted and unique.
        for list in &mut plan {
            list.sort_unstable();
            list.dedup();
        }
        plan
    }

    /// The cell formulas a column move on `sheet` can change the text of, one sorted list per
    /// sheet: those whose precedents reach the columns the move touches — the block itself and the
    /// columns it displaces — and every dynamic formula. The plan
    /// [`gridcraft_model::Workbook::rewrite_refs_many_visiting`] takes, so the command adjusts the
    /// formulas one pass would, instead of walking every formula once per step of the move.
    ///
    /// A formula's references only change when they reach a column between the block's old place
    /// and its new one; everything outside keeps its text (its own cell moves with the block, and
    /// its references with it). The edited sheet's keys are carried to where the block's
    /// permutation puts them, as [`Calc::line_rewrite_plan`] carries a line's.
    pub fn column_move_plan(&self, wb: &Workbook, sheet: usize, from: u32, count: u32, to: u32) -> Vec<Vec<CellRef>> {
        let mut plan = vec![Vec::new(); wb.sheets.len()];
        if count == 0 || from == to {
            return plan;
        }
        // The block and the columns it displaces form one window: the columns at or past `to` and
        // before the block's old end, or those at or past `from` and before the block's new end.
        let lo = from.min(to);
        let far = from.saturating_add(count).max(to.saturating_add(count));
        let hi = far.saturating_sub(1).min(gridcraft_core::MAX_COLS - 1);
        if !self.graph.reaches(sheet, Axis::Cols, lo) {
            // Nothing on the sheet reaches the window: only the dynamic formulas can name it.
            let mut carry_into = |(si, cell): Key| {
                let cell = if si == sheet { CellRef { col: map_block(cell.col, from, count, to), ..cell } } else { cell };
                if let Some(list) = plan.get_mut(si) {
                    list.push(cell);
                }
            };
            self.graph.dynamic.iter().copied().for_each(&mut carry_into);
            for list in &mut plan {
                list.sort_unstable();
                list.dedup();
            }
            return plan;
        }
        // The edited sheet's list usually holds most of the plan; reserving the graph's node count
        // leaves it one buffer, with no reallocation while the rows are walked.
        if let Some(list) = plan.get_mut(sheet) {
            list.reserve(self.graph.nodes.len());
        }
        // Walk the formula nodes row by row in place instead of collecting dependents from the
        // reverse index and sorting them: the chunked node table already groups a row's formulas
        // by column and hands each row out once, so the plan allocates no row list and names each
        // formula once, sorting only the row's mapped columns after the permutation. The node's
        // own areas say whether it reads the window — its unqualified references are its host
        // sheet's, so a matching area is on the edited sheet.
        self.graph.nodes.for_each_row(|si, row, cols| {
            graph::note_plan_row();
            let Some(list) = plan.get_mut(si) else { return };
            let start = list.len();
            for &(col, ref node) in cols {
                let reached = node.is_dynamic() || node.areas.iter().any(|a| a.sheet == sheet && a.range.start.col <= hi && lo <= a.range.end.col);
                if reached {
                    let col = if si == sheet { map_block(col, from, count, to) } else { col };
                    list.push(CellRef::new(row, col));
                }
            }
            let count = list.len() - start;
            if count > 1 {
                let slice = &mut list[start..];
                if count <= 16 {
                    // A row of a sheet holds a handful of formulas; insertion sort beats the
                    // general sort's setup on the three or four mapped columns a row keeps.
                    for i in 1..slice.len() {
                        let cell = slice[i];
                        let mut j = i;
                        while j > 0 && slice[j - 1] > cell {
                            slice[j] = slice[j - 1];
                            j -= 1;
                        }
                        slice[j] = cell;
                    }
                } else {
                    slice.sort_unstable();
                }
            }
        });
        plan
    }

    /// Follows a structural edit the workbook has already taken instead of rebuilding the graph
    /// from every formula: the graph's keys and precedent areas move with the cells and the
    /// rewritten references, and only what the move can change is recalculated. A multi-area line
    /// set is followed through its areas in the order they were applied; a column move as the
    /// block's permutation of the sheet.
    ///
    /// `false` when the edit is beyond the patch — a sheet whose spill areas the edit would move,
    /// a column move off the sheet — and the caller runs [`Calc::recalc_all`] instead, which stays
    /// the safety net there.
    pub fn restructure(&mut self, wb: &mut Workbook, edit: Edit) -> bool {
        let shift = match edit {
            Edit::Lines { sheet, axis, at, count, insert } => {
                // A dynamic array's spill area is laid out from its anchor's result, and the model
                // moves the cells but not that recorded area, so the wholesale pass lays it out
                // again. (It also clears the stale area, which the patch cannot reach.)
                if wb.sheet(sheet).is_none_or(|s| !s.spill_ranges.is_empty() || !s.spill.is_empty()) {
                    return false;
                }
                Shift::Lines { sheet, axis, areas: vec![(at, count)], insert }
            }
            Edit::LineAreas { sheet, axis, areas, insert } => {
                if wb.sheet(sheet).is_none_or(|s| !s.spill_ranges.is_empty() || !s.spill.is_empty()) || areas.is_empty() {
                    return false;
                }
                Shift::Lines { sheet, axis, areas, insert }
            }
            Edit::MoveColumns { sheet, from, count, to } => {
                // A spilled anchor's area does not move with a column, as with a line.
                let spilled = wb.sheet(sheet).is_none_or(|s| !s.spill_ranges.is_empty() || !s.spill.is_empty());
                let inside = u64::from(from) + u64::from(count) <= u64::from(gridcraft_core::MAX_COLS)
                    && u64::from(to) + u64::from(count) <= u64::from(gridcraft_core::MAX_COLS);
                if spilled || count == 0 || from == to || !inside {
                    return false;
                }
                Shift::Block { sheet, from, count, to }
            }
            Edit::SheetAdded => {
                // The sheet went to the end of the list: no index and no cell moved. Only a formula
                // whose references resolved to nothing can find them now (`=Extra!A1` before the
                // sheet `Extra` existed had no precedent area, and so no edge from it either): it
                // is resolved again, which both gives it the edge and recalculates it.
                let again: Vec<Key> = self.graph.nodes.keys_where(|_, node| node.areas.is_empty());
                let seeds = again.clone();
                for key in again {
                    if let Some((node, positioned)) = node_at(wb, key) {
                        self.graph.insert(key, node);
                        self.graph.set_positioned(key, positioned);
                    }
                }
                self.recalculate(wb, seeds);
                return true;
            }
            Edit::SheetRemoved { index } => {
                let len = wb.sheets.len().saturating_add(1);
                if index >= len {
                    return false;
                }
                let map = (0..len)
                    .map(|i| {
                        if i == index {
                            None
                        } else if i > index {
                            Some(i - 1)
                        } else {
                            Some(i)
                        }
                    })
                    .collect();
                Shift::Sheets(map)
            }
            Edit::SheetMoved { from, to } => {
                let len = wb.sheets.len();
                if from >= len || to >= len || from == to {
                    return false;
                }
                let map = (0..len).map(|i| Some(sheet_after_move(i, from, to))).collect();
                Shift::Sheets(map)
            }
        };
        let prof = std::env::var_os("GRIDCRAFT_PROFILE").is_some();
        let tp = prof_now();
        let moved = self.graph.restructure(&shift);
        if prof {
            eprintln!("  graph patch {:.1} ms", prof_now() - tp);
        }
        // A formula whose precedents the patch cannot place (its lines were deleted whole, so the
        // reference is `#REF!` now, or the sheet it read went) is resolved from the workbook.
        let mut seeds = moved.eval;
        for key in moved.rederive {
            if let Some((node, positioned)) = node_at(wb, key) {
                self.graph.insert(key, node);
                self.graph.set_positioned(key, positioned);
            }
            seeds.push(key);
        }
        if !self.spill_errors.is_empty() {
            self.spill_errors.clear();
            for (si, sheet) in wb.sheets.iter().enumerate() {
                for (c, cell) in sheet.cells.iter() {
                    if cell.value == Value::Error(CellError::Spill) {
                        self.spill_errors.insert((si, c));
                    }
                }
            }
        }
        self.circular = std::mem::take(&mut self.circular).into_iter().filter_map(|k| graph::map_key(&shift, k)).collect();
        self.recalculate(wb, seeds);
        true
    }

    /// Evaluates `seeds` and everything that reads them, the way an incremental pass does.
    fn recalculate(&mut self, wb: &mut Workbook, mut seeds: Vec<Key>) {
        seeds.sort_unstable_by_key(|(s, c)| (*s, c.row, c.col));
        seeds.dedup();
        // A formula with references only known while evaluating reads whatever the sheet shows now.
        seeds.extend(self.graph.dynamic.iter().copied());
        let dirty = self.dirty_closure(wb, &seeds, &[]);
        self.run(wb, dirty, false, None);
    }

    /// The formulas to recalculate after `seeds` and every cell of `areas` changed: the seeds
    /// that are formulas, and everything that reads them, directly or through other formulas.
    fn dirty_closure(&self, wb: &Workbook, seeds: &[Key], areas: &[(usize, RangeRef)]) -> Vec<Key> {
        let mut seen: HashSet<Key> = HashSet::default();
        let mut queue: VecDeque<Key> = VecDeque::new();
        // Each range-index entry is listed once in the whole walk: many changed cells under one
        // broad reference (or many formulas inside one) would otherwise list every formula reading
        // it once per cell, which squared the work.
        let mut taken = Taken::default();
        let mut deps = Vec::new();
        for k in seeds {
            if self.graph.nodes.contains_key(k) && seen.insert(*k) {
                queue.push_back(*k);
            }
            deps.clear();
            self.graph.dependents_untaken(k.0, k.1, &mut taken, &mut deps);
            for d in deps.drain(..) {
                if seen.insert(d) {
                    queue.push_back(d);
                }
            }
        }
        for &(si, r) in areas {
            if let Some(sh) = wb.sheet(si) {
                for (c, _) in sh.cells.iter_range(r) {
                    if self.graph.nodes.contains_key(&(si, c)) && seen.insert((si, c)) {
                        queue.push_back((si, c));
                    }
                }
            }
            deps.clear();
            self.graph.dependents_of_range(si, r, &mut deps);
            for d in deps.drain(..) {
                if seen.insert(d) {
                    queue.push_back(d);
                }
            }
        }
        for k in &self.graph.dynamic {
            if seen.insert(*k) {
                queue.push_back(*k);
            }
        }
        while let Some(k) = queue.pop_front() {
            deps.clear();
            self.graph.dependents_untaken(k.0, k.1, &mut taken, &mut deps);
            for d in deps.drain(..) {
                if seen.insert(d) {
                    queue.push_back(d);
                }
            }
        }
        seen.into_iter().collect()
    }

    /// Evaluates the dirty set and writes results (and spills) back.
    fn run(&mut self, wb: &mut Workbook, mut dirty: Vec<Key>, full: bool, mut retained: Option<&mut HashMap<Key, SavedFormulaReason>>) {
        let mut dynamic_again = !self.graph.dynamic.is_empty();
        self.last_recalc_cells = 0;
        let mut seen: HashSet<Key> = HashSet::default();
        if !full {
            self.standing = Standing::default();
        }
        for _round in 0..8 {
            if dirty.is_empty() {
                break;
            }
            // Names are parsed when written: the evaluator reads the stored trees and never parses
            // one at the depth of a use, so every tree must be the one parsed from its definition's
            // present text. That each stored parse sits beside its present text is checked here,
            // at the top of the round.
            debug_assert!(wb.names.parses_follow_texts(), "a defined name's stored parse is not its text's");
            if !full {
                // What each formula held before this calculation touched it.
                for &k in &dirty {
                    if seen.insert(k) {
                        match wb.sheet(k.0).and_then(|s| s.spill_ranges.get(&k.1)) {
                            Some(r) => {
                                self.standing.areas.insert(k, *r);
                            }
                            None => {
                                self.standing.keys.insert(k);
                            }
                        }
                    }
                }
            }
            // Row-major order is a good topological guess; on-demand evaluation fixes the rest.
            dirty.sort_by_key(|(s, c)| (*s, c.row, c.col));
            // The pass reads each formula's stored tree by reference: a formula built from a
            // tree keeps it inline (no `Arc` per formula), so the pass borrows the sheet's trees
            // instead of allocating a shared copy of each one. A formula that carries only text
            // (its tree was dropped) parses once for this round and the pass borrows that parse.
            let wb_ref: &Workbook = wb;
            let mut parsed: Vec<Expr> = Vec::new();
            let mut parsed_keys: Vec<Key> = Vec::new();
            for k in &dirty {
                let Some(f) = wb_ref.sheet(k.0).and_then(|s| s.cell(k.1)).and_then(|c| c.formula.as_ref()) else { continue };
                if f.expr_ref().is_none()
                    && let Ok(e) = gridcraft_formula::parse(&f.text)
                {
                    parsed.push(e);
                    parsed_keys.push(*k);
                }
            }
            let mut exprs: HashMap<Key, &Expr> = HashMap::with_capacity_and_hasher(dirty.len(), Default::default());
            for k in &dirty {
                if let Some(e) = wb_ref.sheet(k.0).and_then(|s| s.cell(k.1)).and_then(|c| c.formula.as_ref()).and_then(|f| f.expr_ref()) {
                    exprs.insert(*k, e);
                }
            }
            for (k, e) in parsed_keys.iter().zip(parsed.iter()) {
                exprs.insert(*k, e);
            }
            let python: HashMap<Key, Value> = dirty
                .iter()
                .filter_map(|k| {
                    wb_ref.sheet(k.0).and_then(|s| s.cell(k.1)).and_then(|c| c.py.as_ref()).and_then(|p| p.result_value()).map(|v| (*k, v))
                })
                .collect();
            let now = self.now();
            let mut rng = self.rng;
            let tp = prof_now();
            let (results, spills, cycles) = {
                let mut host = PassHost::new(wb_ref, &exprs, &mut rng, now).with_python(python);
                if !self.saved_formulas.is_empty() {
                    host.saved_formulas = Some(&self.saved_formulas);
                    host.retained = retained.as_deref_mut();
                }
                host.standing = Some(&self.standing);
                host.iterate = wb.calc.iterative;
                for k in &dirty {
                    host.calculate(*k);
                }
                if host.iterate && !host.members.is_empty() {
                    let passes = host.iterate_loops(&dirty, wb.calc.max_iterations, wb.calc.max_change);
                    if std::env::var_os("GRIDCRAFT_PROFILE").is_some() {
                        eprintln!("  iterative calculation: {} passes over {} formulas", passes, host.tainted.len());
                    }
                }
                (host.results, host.spills, host.cycles)
            };
            self.rng = rng;
            if std::env::var_os("GRIDCRAFT_PROFILE").is_some() {
                eprintln!("  eval {} formulas {:.1} ms", results.len(), prof_now() - tp);
            }
            let tw = prof_now();
            self.last_recalc_cells += results.len();
            // The loops this round finds replace the ones listed for the formulas it evaluated.
            if !self.circular.is_empty() {
                let evaluated: HashSet<Key> = dirty.iter().copied().collect();
                self.circular.retain(|k| !evaluated.contains(k));
            }
            self.circular.extend(cycles);
            let mut spill_changes = self.write_back(wb, &dirty, results, &spills);
            // Formulas with references only known while evaluating (INDIRECT, OFFSET) may have read
            // a spill area before it was laid out: they are evaluated once more.
            if dynamic_again && !spills.is_empty() {
                dynamic_again = false;
                spill_changes.extend(self.graph.dynamic.iter().copied());
            }
            if full {
                // Everything was already evaluated once; spill dependents need another pass.
            }
            if std::env::var_os("GRIDCRAFT_PROFILE").is_some() {
                eprintln!("  write-back {:.1} ms", prof_now() - tw);
            }
            spill_changes.sort_by_key(|(s, c)| (*s, c.row, c.col));
            spill_changes.dedup();
            if spill_changes.is_empty() {
                break;
            }
            dirty = self.dirty_closure(wb, &spill_changes, &[]);
        }
        // Loops among formulas the run did not evaluate stay listed while they are still formulas.
        // Iterative calculation reports none.
        if wb.calc.iterative {
            self.circular.clear();
        } else {
            self.circular.retain(|k| self.graph.nodes.contains_key(k));
        }
    }

    fn write_back(
        &mut self,
        wb: &mut Workbook,
        dirty: &[Key],
        results: HashMap<Key, Value>,
        spills: &HashMap<Key, std::sync::Arc<Array>>,
    ) -> Vec<Key> {
        let mut spill_changes = Vec::new();
        let mut freed = Vec::new();
        for (key, value) in results {
            let Some(sheet) = wb.sheet_mut(key.0) else { continue };
            if let Some(cell) = sheet.cells.value_mut(key.1) {
                if value == Value::Error(CellError::Spill) {
                    self.spill_errors.insert(key);
                } else {
                    self.spill_errors.remove(&key);
                }
                if cell.value != value {
                    cell.value = value;
                }
            }
        }
        for key in dirty {
            let new = spills.get(key);
            let Some(sheet) = wb.sheet_mut(key.0) else { continue };
            let old = sheet.spill_ranges.get(&key.1).copied();
            if old.is_none() && new.is_none() {
                continue;
            }
            // An unchanged spill does not alter any values its dependents read.
            if let (Some(range), Some(array)) = (old, new)
                && spills_as_before(sheet, key.1, range, array)
            {
                continue;
            }
            if let Some(range) = old {
                for cell in range.iter() {
                    sheet.spill.remove(&cell);
                }
                sheet.spill_ranges.remove(&key.1);
            }
            let mut changed_range = old;
            if let Some(array) = new {
                let end = CellRef::new(key.1.row.saturating_add(array.rows as u32 - 1), key.1.col.saturating_add(array.cols as u32 - 1));
                let range = RangeRef::new(key.1, end);
                // Two arrays that want the same cells (see [`Standing`]): a spill already laid out
                // that this anchor outranks on every cell they share is taken over, and recalculated.
                let standing = &self.standing;
                // A spill can only be in the way where it has cells besides its anchor, and an
                // anchor itself blocks the array. When no spilled cell lies in the range, the owners
                // are not scanned: a full recalculation of many disjoint spills stays linear.
                let outranked: Vec<(CellRef, RangeRef)> = if range.iter().any(|cell| cell != key.1 && sheet.spill.contains_key(&cell)) {
                    #[cfg(test)]
                    OWNER_SCANS.with(|n| n.set(n.get() + 1));
                    sheet
                        .spill_ranges
                        .iter()
                        .filter(|(o, r)| {
                            **o != key.1
                                && r.intersection(&range).is_some_and(|shared| {
                                    shared.iter().all(|cell| standing.outranks_at((*key, old), ((key.0, **o), Some(**r)), cell))
                                })
                        })
                        .map(|(o, r)| (*o, *r))
                        .collect()
                } else {
                    Vec::new()
                };
                let blocked = spill_is_blocked(sheet, (*key, old), range, end, standing, array.data.len());
                if !blocked {
                    for (o, r) in outranked {
                        for c in r.iter() {
                            sheet.spill.remove(&c);
                        }
                        sheet.spill_ranges.remove(&o);
                        if let Some(cell) = sheet.cells.value_mut(o) {
                            cell.value = Value::Error(CellError::Spill);
                            self.spill_errors.insert((key.0, o));
                        }
                        spill_changes.push((key.0, o));
                        self.graph.dependents_of_range(key.0, r, &mut spill_changes);
                        freed.push((key.0, r));
                    }
                }
                if blocked {
                    if let Some(cell) = sheet.cells.value_mut(key.1) {
                        cell.value = Value::Error(CellError::Spill);
                        self.spill_errors.insert(*key);
                    }
                    let mut blocked_dependents = Vec::new();
                    self.graph.dependents_of_range(key.0, range, &mut blocked_dependents);
                    spill_changes.extend(blocked_dependents.into_iter().filter(|dependent| dependent != key));
                } else {
                    fill_spill(sheet, key.1, range, array);
                    changed_range = Some(changed_range.map_or(range, |previous| previous.union(&range)));
                }
            }
            if let Some(range) = changed_range {
                let mut dependents = Vec::new();
                self.graph.dependents_of_range(key.0, range, &mut dependents);
                let freed_old_range = match (old, sheet.spill_ranges.get(&key.1)) {
                    (Some(previous), Some(current)) => !(current.contains(previous.start) && current.contains(previous.end)),
                    (_, None) => true,
                    (None, Some(_)) => false,
                };
                spill_changes.extend(dependents.into_iter().filter(|dependent| dependent != key || freed_old_range));
            }
            if let Some(previous) = old
                && !sheet.spill_ranges.get(&key.1).is_some_and(|current| current.contains(previous.start) && current.contains(previous.end))
            {
                freed.push((key.0, previous));
            }
        }
        for (sheet_index, range) in freed {
            spill_changes.extend(self.unblock_candidates(wb, sheet_index, range.end));
        }
        spill_changes
    }
}

// Owner scans done by `write_back`, to check that disjoint spills never walk every owner.
#[cfg(test)]
thread_local! {
    pub(crate) static OWNER_SCANS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Whether the array at `anchor` (with the area the sheet showed for it) can't be laid out over
/// `range`. A spill already laid out that `anchor` outranks does not block it: it is taken over
/// when written back.
fn spill_is_blocked(
    sheet: &gridcraft_model::Sheet,
    (anchor, now): (Key, Option<RangeRef>),
    range: RangeRef,
    end: CellRef,
    standing: &Standing,
    array_len: usize,
) -> bool {
    let outranked = |cell: CellRef| {
        sheet
            .spill_ranges
            .iter()
            .any(|(o, r)| *o != anchor.1 && r.contains(cell) && standing.outranks_at((anchor, now), ((anchor.0, *o), Some(*r)), cell))
    };
    end.row >= gridcraft_core::MAX_ROWS
        || end.col >= gridcraft_core::MAX_COLS
        || range.iter().any(|cell| cell != anchor.1 && (sheet.cells.has(cell) || (sheet.spill.contains_key(&cell) && !outranked(cell))))
        || sheet.merges.iter().any(|merge| merge.intersects(&range))
        || (array_len > 1 && sheet.tables.iter().any(|table| table.range.contains(anchor.1)))
}

fn fill_spill(sheet: &mut gridcraft_model::Sheet, anchor: CellRef, range: RangeRef, array: &Array) {
    for (index, cell) in range.iter().enumerate() {
        if cell != anchor {
            sheet.spill.insert(cell, array.data.get(index).cloned().unwrap_or_default());
        }
    }
    sheet.spill_ranges.insert(anchor, range);
}

/// Current date-time as a serial (1900 system), from the system clock (browser clock on wasm).
/// UTC; the local offset isn't available without platform calls. Falls back to a fixed date only
/// when no clock is available.
pub fn now_serial() -> f64 {
    gridcraft_core::date::unix_now_ms().map_or(46302.5, gridcraft_core::date::serial_from_unix_ms)
}

/// Evaluates a formula in the context of a cell without storing it (conditional formats, data
/// validation, Evaluate Formula, Name Manager previews, the CLI `eval`).
pub fn evaluate(wb: &Workbook, sheet: usize, at: CellRef, formula: &str) -> Value {
    let body = formula.strip_prefix('=').unwrap_or(formula);
    let Ok(expr) = gridcraft_formula::parse(body) else { return Value::Error(CellError::Name) };
    evaluate_expr(wb, sheet, at, &expr)
}

pub fn evaluate_expr(wb: &Workbook, sheet: usize, at: CellRef, expr: &Expr) -> Value {
    evaluate_expr_at(wb, sheet, at, expr, true)
}

/// Like [`evaluate_expr`] for a sub-expression of a larger formula (Evaluate Formula's steps): Excel's
/// snap to zero applies at a formula's root only, so an inner `A1-B1` keeps its IEEE residue.
pub fn evaluate_inner_expr(wb: &Workbook, sheet: usize, at: CellRef, expr: &Expr) -> Value {
    evaluate_expr_at(wb, sheet, at, expr, false)
}

fn evaluate_expr_at(wb: &Workbook, sheet: usize, at: CellRef, expr: &Expr, root: bool) -> Value {
    let exprs = HashMap::default();
    let mut rng = 0x1234_5678_9ABC_DEF0u64;
    let mut host = PassHost::new(wb, &exprs, &mut rng, now_serial());
    host.one_shot = true;
    let mut ev = Evaluator::new(&mut host, sheet, at);
    if root { ev.value_root(expr) } else { ev.value(expr) }
}

/// What [`evaluate_bounded`] found: the formula's reference (not read), its value, or that it ran
/// out of work.
#[derive(Clone, Debug)]
pub enum Bounded {
    /// The formula is a reference (`$B$1:$B$9`, a name for one, `OFFSET(…)`): its areas, unread.
    Areas(Vec<crate::eval::Area>),
    Value(Value),
    /// The formula needed more than the work it was given.
    Exhausted,
}

/// Evaluates a formula in the context of a cell with at most `work` units of work (one per
/// expression evaluated, per cell read, …), keeping a reference result as its areas so the caller
/// can read as much of them as it needs (a validation list's search source).
pub fn evaluate_bounded(wb: &Workbook, sheet: usize, at: CellRef, formula: &str, work: u64) -> Bounded {
    let body = formula.strip_prefix('=').unwrap_or(formula);
    let Ok(expr) = gridcraft_formula::parse(body) else { return Bounded::Value(Value::Error(CellError::Name)) };
    let exprs = HashMap::default();
    let mut rng = 0x1234_5678_9ABC_DEF0u64;
    let mut host = PassHost::new(wb, &exprs, &mut rng, now_serial());
    host.one_shot = true;
    let mut ev = Evaluator::new(&mut host, sheet, at).with_work(work);
    let r = ev.eval(&expr);
    if ev.is_exhausted() {
        return Bounded::Exhausted;
    }
    match r {
        crate::eval::Ev::R(areas) => Bounded::Areas(areas),
        crate::eval::Ev::V(v) => Bounded::Value(v),
        crate::eval::Ev::L(_) => Bounded::Value(Value::Error(CellError::Calc)),
    }
}

fn prof_now() -> f64 {
    gridcraft_core::date::unix_now_ms().unwrap_or(0.0)
}

#[cfg(test)]
pub(crate) mod tests {
    use std::time::Duration;

    use gridcraft_core::{CellRef, RangeRef, Value};
    use gridcraft_model::{Cell, Formula, Workbook};

    use super::{Calc, HashMap, Host, Intervals, Key, PassHost, index_spills};

    /// xorshift64 for repeatable pseudo-random cases.
    fn rng(state: &mut u64) -> u64 {
        *state ^= *state << 13;
        *state ^= *state >> 7;
        *state ^= *state << 17;
        *state
    }

    fn found(iv: &Intervals<u32>, a: u32, b: u32) -> Vec<u32> {
        let mut v = Vec::new();
        iv.query(a, b, &mut |t| v.push(*t));
        v.sort_unstable();
        v
    }

    /// The workbook a line edit leaves behind, built the way the adapter builds it: the cells move
    /// and every formula is rewritten with `adjust`.
    fn with_lines(wb: &Workbook, at: u32, count: u32, insert: bool) -> Workbook {
        use gridcraft_formula::adjust::{Axis, Edit as Rewrite, adjust_if_changed};
        let mut edited = wb.clone();
        let name = edited.sheet(0).map(|s| s.name.clone()).unwrap_or_default();
        let rewrite = if insert { Rewrite::Insert { axis: Axis::Rows, at, count } } else { Rewrite::Delete { axis: Axis::Rows, at, count } };
        if let Some(sheet) = edited.sheet_mut(0) {
            if insert {
                sheet.cells.shift_rows(at, i64::from(count));
                sheet.insert_lines(Axis::Rows, at, count);
            } else {
                sheet.take_cells(RangeRef::rows(at, at.saturating_add(count).saturating_sub(1)));
                sheet.cells.shift_rows(at.saturating_add(count), -i64::from(count));
                sheet.shift_features(Axis::Rows, at, count, false);
            }
            let formulas: Vec<(CellRef, std::sync::Arc<Formula>)> =
                sheet.cells.iter().filter_map(|(c, cell)| cell.formula.clone().map(|f| (c, f))).collect();
            for (c, formula) in formulas {
                if let Some(expr) = formula.expr()
                    && let Some(next) = adjust_if_changed(&expr, &name, &name, &rewrite)
                    && let Some(cell) = sheet.cells.get_mut(c)
                {
                    cell.formula = Some(std::sync::Arc::new(Formula::from_expr(next)));
                }
            }
        }
        edited
    }

    /// References to a line-edited sheet from the other sheets move with the same `adjust` call
    /// the adapter makes; `with_lines` above rewrites the edited sheet's own formulas only.
    fn rewrite_other_sheets(wb: &mut Workbook, target: &str, at: u32, count: u32, insert: bool) {
        use gridcraft_formula::adjust::{Axis, Edit as Rewrite, adjust_if_changed};
        let rewrite = if insert { Rewrite::Insert { axis: Axis::Rows, at, count } } else { Rewrite::Delete { axis: Axis::Rows, at, count } };
        for si in 1..wb.sheets.len() {
            let host = wb.sheet(si).map(|s| s.name.clone()).unwrap_or_default();
            let Some(sheet) = wb.sheet_mut(si) else { continue };
            let formulas: Vec<(CellRef, std::sync::Arc<Formula>)> =
                sheet.cells.iter().filter_map(|(c, cell)| cell.formula.clone().map(|f| (c, f))).collect();
            for (c, formula) in formulas {
                let Some(expr) = formula.expr() else { continue };
                let Some(next) = adjust_if_changed(&expr, &host, target, &rewrite) else { continue };
                let mut next = Formula::from_expr(next);
                next.array = formula.array;
                next.dynamic = formula.dynamic;
                if let Some(cell) = sheet.cells.get_mut(c) {
                    cell.formula = Some(std::sync::Arc::new(next));
                }
            }
        }
    }

    /// Every value of a sheet's first block, for comparing two documents.
    fn block(wb: &Workbook) -> Vec<Value> {
        let mut out = Vec::new();
        if let Some(sheet) = wb.sheet(0) {
            for row in 0..12u32 {
                for col in 0..3u32 {
                    out.push(sheet.value(CellRef::new(row, col)));
                }
            }
        }
        out
    }

    /// A line edit's rewrite list is the formulas the edit can change: those reading the edited
    /// sheet at or past the line, plus every dynamic formula (whose references are only known
    /// while evaluating). A formula whose references all end above the line, a formula with no
    /// references and a reader of another sheet's unchanged lines are not named.
    #[test]
    fn a_line_edit_names_the_formulas_it_reaches() {
        use gridcraft_formula::adjust::Axis;
        use gridcraft_model::Sheet;
        let mut wb = Workbook::new();
        wb.sheets[0] = std::sync::Arc::new(Sheet::new("Data"));
        let at = |a1: &str| CellRef::parse(a1).expect("a cell");
        if let Some(sheet) = wb.sheet_mut(0) {
            sheet.cells.set(at("A2"), Cell::value(Value::Number(1.0)));
            sheet.cells.set(at("A7"), Cell::value(Value::Number(2.0)));
            sheet.cells.set(at("B1"), Cell::formula(Formula::new("=A2")));
            sheet.cells.set(at("C1"), Cell::formula(Formula::new("=A7")));
            sheet.cells.set(at("D1"), Cell::formula(Formula::new("=SUM(A2:A7)")));
            sheet.cells.set(at("E1"), Cell::formula(Formula::new("=1+2")));
            sheet.cells.set(at("F1"), Cell::formula(Formula::new("=INDIRECT(\"A7\")")));
        }
        wb.sheets.push(std::sync::Arc::new(Sheet::new("Totals")));
        if let Some(sheet) = wb.sheet_mut(1) {
            sheet.cells.set(at("A1"), Cell::formula(Formula::new("=Data!A2")));
            sheet.cells.set(at("A2"), Cell::formula(Formula::new("=Data!A7")));
        }
        let mut calc = Calc::new();
        calc.recalc_all(&mut wb);
        // A line inserted before row 5 (index 4): what reads rows 5 and below can move.
        let named = calc.formulas_reading_from(0, Axis::Rows, 4);
        let expected = [(0, at("C1")), (0, at("D1")), (0, at("F1")), (1, at("A2"))];
        assert_eq!(named, expected, "the edit names exactly the formulas it reaches");
        // Below every reference, only the dynamic formula stays (its references are only known
        // while evaluating).
        assert_eq!(calc.formulas_reading_from(0, Axis::Rows, 7), vec![(0, at("F1"))]);
    }

    /// The plan a line rewrite takes: the formulas the edit reaches, carried to where the line
    /// moves them on the edited sheet, another sheet's readers left at their keys, and nothing a
    /// line deletes. Several edits carry a key through each of them in order; a line below every
    /// formula plans nothing at all.
    #[test]
    fn a_line_rewrite_plan_carries_the_reached_formulas_to_their_new_cells() {
        use super::LineEdit;
        use gridcraft_formula::adjust::Axis;
        use gridcraft_model::Sheet;
        let mut wb = Workbook::new();
        wb.sheets[0] = std::sync::Arc::new(Sheet::new("Data"));
        let at = |a1: &str| CellRef::parse(a1).expect("a cell");
        if let Some(sheet) = wb.sheet_mut(0) {
            sheet.cells.set(at("A2"), Cell::value(Value::Number(1.0)));
            sheet.cells.set(at("A9"), Cell::value(Value::Number(2.0)));
            sheet.cells.set(at("B1"), Cell::formula(Formula::new("=A2")));
            sheet.cells.set(at("C7"), Cell::formula(Formula::new("=A9")));
            sheet.cells.set(at("D7"), Cell::formula(Formula::new("=SUM(A2:A9)")));
            sheet.cells.set(at("D1"), Cell::formula(Formula::new("=SUM(A2:A9)")));
        }
        wb.sheets.push(std::sync::Arc::new(Sheet::new("Totals")));
        if let Some(sheet) = wb.sheet_mut(1) {
            sheet.cells.set(at("A1"), Cell::formula(Formula::new("=Data!A9")));
        }
        let mut calc = Calc::new();
        calc.recalc_all(&mut wb);
        // A row inserted before row 5: C7 and D7 (they read A9) and D1 (its range spans the line)
        // move down one row; B1 reads a cell above the line and stays, so it is not planned.
        let plan = calc.line_rewrite_plan(&wb, 0, Axis::Rows, &[LineEdit { at: 4, count: 1, insert: true }]);
        assert_eq!(plan[0], vec![at("D1"), at("C8"), at("D8")]);
        assert_eq!(plan[1], vec![at("A1")], "a reader of another sheet keeps its key");
        // Two deletes in the order a line command applies them (the last area first): a key moves
        // through both, and one whose line a delete takes has no place left.
        let deletes = [LineEdit { at: 7, count: 1, insert: false }, LineEdit { at: 5, count: 1, insert: false }];
        assert_eq!(calc.line_rewrite_plan(&wb, 0, Axis::Rows, &deletes)[0], vec![at("D1"), at("C6"), at("D6")]);
        // Below every formula there is nothing to plan: the rewrite then reads no cell formula.
        let plan = calc.line_rewrite_plan(&wb, 0, Axis::Rows, &[LineEdit { at: 20, count: 1, insert: true }]);
        assert!(plan.iter().all(Vec::is_empty), "a line below the data plans nothing");
    }

    /// A column move's plan names the formulas the block can change — those reading the block or
    /// the columns it displaces, plus every dynamic formula — and carries each to where the
    /// block's permutation puts it. A formula that moves with the block but reads outside it keeps
    /// its text and is not named; another sheet's reader stays at its key.
    #[test]
    fn a_column_move_plan_names_the_formulas_the_move_reaches() {
        use gridcraft_model::Sheet;
        let mut wb = Workbook::new();
        wb.sheets[0] = std::sync::Arc::new(Sheet::new("Data"));
        let at = |a1: &str| CellRef::parse(a1).expect("a cell");
        if let Some(sheet) = wb.sheet_mut(0) {
            for col in 0..8u32 {
                sheet.cells.set(CellRef::new(1, col), Cell::value(Value::Number(f64::from(col))));
            }
            sheet.cells.set(at("D1"), Cell::formula(Formula::new("=A1")));
            sheet.cells.set(at("E1"), Cell::formula(Formula::new("=B1")));
            sheet.cells.set(at("G1"), Cell::formula(Formula::new("=SUM(A1:E1)")));
            sheet.cells.set(at("H1"), Cell::formula(Formula::new("=INDIRECT(\"B1\")")));
            // Inside the block, reading a column the move leaves alone: moved, not renamed.
            sheet.cells.set(at("C2"), Cell::formula(Formula::new("=A2")));
        }
        wb.sheets.push(std::sync::Arc::new(Sheet::new("Totals")));
        if let Some(sheet) = wb.sheet_mut(1) {
            sheet.cells.set(at("A1"), Cell::formula(Formula::new("=Data!B1")));
        }
        let mut calc = Calc::new();
        calc.recalc_all(&mut wb);
        // B:C laid down before F: the block and the columns it displaces are B..E. E1 moves to
        // C1, the dynamic formula and the spanning reader stay, D1 (reading A) is not renamed.
        super::graph::take_range_entries();
        super::graph::take_plan_rows();
        super::graph::take_plan_direct_rows();
        let plan = calc.column_move_plan(&wb, 0, 1, 2, 3);
        assert_eq!(plan[0], vec![at("C1"), at("G1"), at("H1")]);
        assert_eq!(plan[1], vec![at("A1")], "a reader of another sheet keeps its key");
        // The plan walks the formula nodes by row in place, naming each formula once in its
        // row's column order; it never collects dependents from the reverse index, builds a row
        // list or sorts the plan.
        assert_eq!(super::graph::take_range_entries(), 0, "the column move's plan does not read the reverse index");
        assert_eq!(super::graph::take_plan_rows(), 3, "it visits each node row once: Data's two rows and Totals' one");
        assert_eq!(super::graph::take_plan_direct_rows(), 3, "each node row is visited straight from the chunked row table");
        // A move right of every reference reaches no cell formula but the dynamic one, and walks
        // no node row at all.
        super::graph::take_plan_rows();
        super::graph::take_plan_direct_rows();
        let plan = calc.column_move_plan(&wb, 0, 10, 1, 12);
        assert_eq!(plan[0], vec![at("H1")], "only a dynamic formula is always named");
        assert!(plan[1].is_empty());
        assert_eq!(super::graph::take_plan_rows(), 0, "a move right of every precedent answers from the dynamic set without walking the rows");
        assert_eq!(super::graph::take_plan_direct_rows(), 0, "and borrows no node row from the table");
    }

    /// The graph remembers the furthest line its precedent areas reach, so a line past every one
    /// of them names nothing without walking the index — and a structural edit keeps the reach
    /// honest: an insertion that grows a range raises it, so the line just past the old end is
    /// still answered.
    #[test]
    fn a_line_past_every_precedent_names_nothing_without_a_scan() {
        use super::Edit;
        use gridcraft_formula::adjust::Axis;
        use gridcraft_model::Sheet;
        let at = |a1: &str| CellRef::parse(a1).expect("a cell");
        let mut wb = Workbook::new();
        wb.sheets[0] = std::sync::Arc::new(Sheet::new("Data"));
        if let Some(sheet) = wb.sheet_mut(0) {
            sheet.cells.set(at("A1"), Cell::value(Value::Number(1.0)));
            sheet.cells.set(at("B1"), Cell::formula(Formula::new("=SUM(A1:A3)")));
            sheet.cells.set(at("B4"), Cell::formula(Formula::new("=A3")));
        }
        let mut calc = Calc::new();
        calc.recalc_all(&mut wb);
        assert!(calc.graph.reaches(0, Axis::Rows, 2));
        assert!(!calc.graph.reaches(0, Axis::Rows, 3), "a line past the last precedent reaches none");
        assert!(calc.formulas_reading_from(0, Axis::Rows, 3).is_empty());
        assert!(calc.line_rewrite_plan(&wb, 0, Axis::Rows, &[super::LineEdit { at: 3, count: 1, insert: true }]).iter().all(Vec::is_empty));
        // A row inserted inside `A1:A3` grows it to `A1:A4`: the reach moves with it, and the line
        // just past the old end is answered again.
        let mut edited = with_lines(&wb, 2, 1, true);
        assert!(calc.restructure(&mut edited, Edit::Lines { sheet: 0, axis: Axis::Rows, at: 2, count: 1, insert: true }));
        assert!(calc.graph.reaches(0, Axis::Rows, 3));
        let named = calc.formulas_reading_from(0, Axis::Rows, 3);
        assert_eq!(named, vec![(0, at("B1")), (0, at("B5"))], "the grown range and the moved reader read row 4");
        assert!(calc.formulas_reading_from(0, Axis::Rows, 4).is_empty());
    }

    /// A structural edit moves the graph with the cells instead of rebuilding it, and it leaves the
    /// values a whole recalculation gives: a range an insertion spans gains its lines, a deletion
    /// takes the cells it removed and the formula that read them is `#REF!`, and an empty precedent
    /// list is resolved again when the sheet it names is added.
    #[test]
    fn a_structural_edit_moves_the_graph_and_agrees_with_a_whole_recalculation() {
        use super::Edit;
        use gridcraft_formula::adjust::Axis;
        let mut wb = Workbook::new();
        if let Some(sheet) = wb.sheet_mut(0) {
            for row in 1..=6u32 {
                sheet.cells.set(CellRef::new(row, 0), Cell::value(Value::Number(f64::from(row * 10))));
            }
            sheet.cells.set(CellRef::new(0, 1), Cell::formula(Formula::new("=SUM($A$2:$A$7)")));
            sheet.cells.set(CellRef::new(1, 1), Cell::formula(Formula::new("=ROWS($A$2:$A$7)")));
            sheet.cells.set(CellRef::new(2, 1), Cell::formula(Formula::new("=A3*2")));
            sheet.cells.set(CellRef::new(3, 1), Cell::formula(Formula::new("=A3")));
            sheet.cells.set(CellRef::new(4, 1), Cell::formula(Formula::new("=Extra!A1")));
        }
        let mut calc = Calc::new();
        calc.recalc_all(&mut wb);

        // Two rows inserted over the block at row 3.
        let mut edited = with_lines(&wb, 3, 2, true);
        assert!(
            calc.restructure(&mut edited, Edit::Lines { sheet: 0, axis: Axis::Rows, at: 3, count: 2, insert: true }),
            "the graph follows the cells"
        );
        let mut whole = edited.clone();
        Calc::new().recalc_all(&mut whole);
        assert_eq!(block(&edited), block(&whole), "the insertion leaves what a whole recalculation gives");
        let value = |at: &str| CellRef::parse(at).and_then(|c| edited.sheet(0).map(|s| s.value(c)));
        assert_eq!(value("B2"), Some(Value::Number(8.0)), "the range an insertion spans gained two lines");
        assert_eq!(value("B3"), Some(Value::Number(40.0)), "a reference above the edit keeps its cell");

        // One row deleted: the cell the formula read is gone, so it is `#REF!` now.
        let mut deleted = with_lines(&edited, 4, 1, false);
        assert!(calc.restructure(&mut deleted, Edit::Lines { sheet: 0, axis: Axis::Rows, at: 4, count: 1, insert: false }));
        let mut whole = deleted.clone();
        Calc::new().recalc_all(&mut whole);
        assert_eq!(block(&deleted), block(&whole), "the deletion leaves what a whole recalculation gives");

        // The sheet the empty precedent list named is there now: the formula resolves to its cell.
        if let Some(sheet) = deleted.sheet_mut(0) {
            sheet.name = "Data".into();
        }
        deleted.sheets.push(std::sync::Arc::new(gridcraft_model::Sheet::new("Extra")));
        if let Some(extra) = deleted.sheet_mut(1) {
            extra.cells.set(CellRef::new(0, 0), Cell::value(Value::Number(7.0)));
        }
        assert!(calc.restructure(&mut deleted, Edit::SheetAdded));
        let mut whole = deleted.clone();
        Calc::new().recalc_all(&mut whole);
        assert_eq!(block(&deleted), block(&whole), "the added sheet leaves what a whole recalculation gives");
        // `=Extra!A1` started at B5, moved to B7 with the insertion and back to B6 with the deletion.
        assert_eq!(deleted.sheet(0).map(|s| s.value(CellRef::new(5, 1))), Some(Value::Number(7.0)), "=Extra!A1 found its cell");

        // A sheet whose spill areas a line edit moved is laid out again whole: the patch declines.
        if let Some(sheet) = wb.sheet_mut(0) {
            sheet.cells.set(CellRef::new(9, 1), Cell::formula(Formula::new("=SEQUENCE(2,1,1,1)")));
        }
        let mut spilled = Calc::new();
        spilled.recalc_all(&mut wb);
        let mut shifted = with_lines(&wb, 1, 1, true);
        assert!(
            !spilled.restructure(&mut shifted, Edit::Lines { sheet: 0, axis: Axis::Rows, at: 1, count: 1, insert: true }),
            "a spilled sheet is rebuilt"
        );
    }

    /// A row line edit moves the node table's rows and each precedent column's row map whole: an
    /// insertion, a single deletion and a multi-area deletion all leave the graph answering what a
    /// whole recalculation gives, a reader on another sheet follows the shifted rows, and a formula
    /// whose precedent row was deleted is `#REF!` (resolved again from the workbook).
    #[test]
    fn a_row_line_edit_moves_node_rows_and_precedent_blocks_in_place() {
        use super::Edit;
        use gridcraft_formula::adjust::Axis;
        use gridcraft_model::Sheet;
        let at = |a1: &str| CellRef::parse(a1).expect("a cell");
        let mut wb = Workbook::new();
        wb.sheets[0] = std::sync::Arc::new(Sheet::new("Data"));
        wb.sheets.push(std::sync::Arc::new(Sheet::new("Totals")));
        {
            let sheet = wb.sheet_mut(0).expect("Data");
            for row in 1..=30u32 {
                sheet.cells.set(CellRef::new(row - 1, 0), Cell::value(Value::Number(f64::from(row))));
                sheet.cells.set(CellRef::new(row - 1, 1), Cell::value(Value::Number(f64::from(row * 2))));
                sheet.cells.set(CellRef::new(row - 1, 2), Cell::formula(Formula::new(&format!("=A{row}+B{row}"))));
            }
            sheet.cells.set(at("D1"), Cell::formula(Formula::new("=SUM(A2:A12)")));
            sheet.cells.set(at("D2"), Cell::formula(Formula::new("=A15*10")));
        }
        {
            let sheet = wb.sheet_mut(1).expect("Totals");
            sheet.cells.set(at("A1"), Cell::formula(Formula::new("=Data!A10")));
            sheet.cells.set(at("A2"), Cell::formula(Formula::new("=SUM(Data!C1:C30)")));
        }
        let mut calc = Calc::new();
        calc.recalc_all(&mut wb);
        let check = |wb: &Workbook, what: &str| {
            let mut whole = wb.clone();
            Calc::new().recalc_all(&mut whole);
            assert_eq!(all_values(wb), all_values(&whole), "{what}: the patch leaves what a whole recalculation gives");
        };

        // One row inserted inside the range: the graph follows with the node rows and row maps
        // moved whole, never through the generic per-row rebuild.
        let mut inserted = with_lines(&wb, 8, 1, true);
        rewrite_other_sheets(&mut inserted, "Data", 8, 1, true);
        super::graph::take_cell_rows_mapped();
        super::graph::take_remap_sets();
        super::graph::take_row_line_rows();
        super::graph::take_row_line_dep_maps();
        assert!(calc.restructure(&mut inserted, Edit::Lines { sheet: 0, axis: Axis::Rows, at: 8, count: 1, insert: true }));
        assert_eq!(super::graph::take_remap_sets(), 0, "an insertion does not walk the generic dependent-set remap");
        assert_row_line_path();
        check(&inserted, "insertion");
        assert_eq!(inserted.sheet(0).map(|s| s.value(at("D1"))), Some(Value::Number(77.0)), "the grown range spans the blank inserted row");
        assert_eq!(inserted.sheet(0).map(|s| s.value(at("D2"))), Some(Value::Number(150.0)), "=A15*10 followed its cell to A16");
        assert_eq!(inserted.sheet(1).map(|s| s.value(at("A1"))), Some(Value::Number(10.0)), "the cross-sheet reader moved with Data!A10");
        assert_eq!(inserted.sheet(1).map(|s| s.value(at("A2"))), Some(Value::Number(1395.0)), "the cross-sheet range spans the inserted row");

        // One deletion takes the precedent row of `=A16*10` and the formula resolves to `#REF!`;
        // the cross-sheet reader keeps following.
        let mut deleted = with_lines(&inserted, 15, 1, false);
        rewrite_other_sheets(&mut deleted, "Data", 15, 1, false);
        super::graph::take_cell_rows_mapped();
        super::graph::take_remap_sets();
        super::graph::take_row_line_rows();
        super::graph::take_row_line_dep_maps();
        assert!(calc.restructure(&mut deleted, Edit::Lines { sheet: 0, axis: Axis::Rows, at: 15, count: 1, insert: false }));
        assert_eq!(super::graph::take_remap_sets(), 0, "a deletion does not walk the generic dependent-set remap");
        assert_row_line_path();
        check(&deleted, "deletion");
        assert_eq!(deleted.sheet(0).map(|s| s.value(at("D2"))), Some(Value::Error(gridcraft_core::CellError::Ref)), "the deleted cell is #REF!");
        assert_eq!(
            deleted.sheet(1).map(|s| s.value(at("A1"))),
            Some(Value::Number(10.0)),
            "the cross-sheet reader above the deletion keeps its cell"
        );

        // A multi-area delete (two areas, the last first as the command applies them) keeps the
        // same path and the state a whole recalculation gives.
        let areas = [(20u32, 2u32), (11, 1)];
        let mut multi = with_lines_many(&deleted, &areas);
        super::graph::take_cell_rows_mapped();
        super::graph::take_row_line_rows();
        super::graph::take_row_line_dep_maps();
        assert!(calc.restructure(&mut multi, Edit::LineAreas { sheet: 0, axis: Axis::Rows, areas: areas.to_vec(), insert: false }));
        assert_row_line_path();
        check(&multi, "multi-area delete");
    }

    /// The row-line patch moved the edited sheet's node rows whole and shifted each precedent
    /// column's row map in place: the generic per-row rebuild and the generic set remap are not used.
    fn assert_row_line_path() {
        assert_eq!(super::graph::take_cell_rows_mapped(), 0, "the patch does not map each precedent row into a rebuilt map");
        assert!(super::graph::take_row_line_rows() > 0, "the edited sheet's node rows move whole to their mapped row");
        assert!(super::graph::take_row_line_dep_maps() > 0, "each precedent column's row map shifts in place");
    }

    /// A workbook whose sheet 0 has the deleted `areas` (command order, last first) taken out of
    /// its cells and features and every formula in the workbook rewritten for them.
    fn with_lines_many(wb: &Workbook, areas: &[(u32, u32)]) -> Workbook {
        use gridcraft_formula::adjust::{Axis, Edit as Rewrite};
        let mut edited = wb.clone();
        let name = edited.sheet(0).map(|s| s.name.clone()).unwrap_or_default();
        let mut ascending = areas.to_vec();
        ascending.sort_unstable();
        if let Some(sheet) = edited.sheet_mut(0) {
            sheet.cells.delete_rows(&ascending);
            for &(at, count) in &ascending {
                sheet.shift_features(Axis::Rows, at, count, false);
            }
        }
        let edits: Vec<Rewrite> = areas.iter().map(|&(at, count)| Rewrite::Delete { axis: Axis::Rows, at, count }).collect();
        edited.rewrite_refs_many(&name, &edits).expect("the rewrite");
        edited
    }

    /// Every value of every sheet, for comparing two documents cell for cell.
    fn all_values(wb: &Workbook) -> Vec<(usize, CellRef, Value)> {
        let mut out = Vec::new();
        for (si, sheet) in wb.sheets.iter().enumerate() {
            for (c, cell) in sheet.cells.iter() {
                out.push((si, c, cell.value.clone()));
            }
        }
        out
    }

    /// The reverse index moves with the cells, not only the nodes: after an insertion a precedent
    /// is found under its new key through the single-cell, column and wide-range indexes, a
    /// dependent on another sheet follows its formula, and later edits reach all of them — the
    /// deletion that takes the lines back leaves the same answers a whole recalculation gives.
    #[test]
    fn a_structural_edit_moves_the_reverse_index_in_place() {
        use super::Edit;
        use gridcraft_formula::adjust::Axis;
        use std::sync::Arc;

        let at = |s: &str| CellRef::parse(s).unwrap();
        let mut wb = Workbook::new();
        wb.sheets[0] = Arc::new(gridcraft_model::Sheet::new("Data"));
        wb.sheets.push(Arc::new(gridcraft_model::Sheet::new("Lookup")));
        {
            let data = wb.sheet_mut(0).expect("Data");
            for row in 0..10u32 {
                data.cells.set(CellRef::new(row, 0), Cell::value(Value::Number(f64::from(row + 1))));
            }
            data.cells.set(at("B1"), Cell::formula(Formula::new("=SUM($A$1:$A$6)")));
            data.cells.set(at("B2"), Cell::formula(Formula::new("=SUM(A:A)")));
            data.cells.set(at("B20"), Cell::formula(Formula::new("=SUM(1:6)")));
            data.cells.set(at("B4"), Cell::formula(Formula::new("=INDIRECT(\"A\"&7)")));
            let lookup = wb.sheet_mut(1).expect("Lookup");
            lookup.cells.set(at("A1"), Cell::formula(Formula::new("=SUM(Data!A2:A5)")));
        }
        let mut calc = Calc::new();
        calc.recalc_all(&mut wb);

        // Two rows inserted at row index 2: cells from A3 down move, the formulas with them.
        let mut edited = with_lines(&wb, 2, 2, true);
        rewrite_other_sheets(&mut edited, "Data", 2, 2, true);
        assert!(calc.restructure(&mut edited, Edit::Lines { sheet: 0, axis: Axis::Rows, at: 2, count: 2, insert: true }));
        let mut whole = edited.clone();
        Calc::new().recalc_all(&mut whole);
        assert_eq!(all_values(&edited), all_values(&whole), "the insertion leaves what a whole recalculation gives");

        // The node on another sheet moved its own area too, though its key stayed.
        use crate::eval::Area;
        assert_eq!(
            calc.graph.precedents_of((1, at("A1"))),
            vec![Area { sheet: 0, range: RangeRef::new(at("A2"), at("A7")) }],
            "the cross-sheet range spans the insertion"
        );

        // A5 is the old A3: every index answers under the new key, and the wide formula moved
        // below the insertion with its own cells.
        let mut deps = Vec::new();
        calc.graph.dependents(0, at("A5"), &mut deps);
        deps.sort_unstable();
        assert_eq!(deps, vec![(0, at("B1")), (0, at("B2")), (0, at("B22")), (1, at("A1"))]);

        // An edit through the moved indexes updates the formula on the same sheet and on another.
        edited.sheet_mut(0).expect("Data").cells.set(at("A5"), Cell::value(Value::Number(100.0)));
        calc.cells_changed(&mut edited, &[(0, at("A5"))]);
        let mut whole = edited.clone();
        Calc::new().recalc_all(&mut whole);
        assert_eq!(all_values(&edited), all_values(&whole), "an edit reaches the formulas through the moved index");
        // The wide range spans the insertion, so a cell in its new row reaches only that formula.
        let before = edited.sheet(0).expect("Data").value(at("B1"));
        edited.sheet_mut(0).expect("Data").cells.set(at("C5"), Cell::value(Value::Number(7.0)));
        calc.cells_changed(&mut edited, &[(0, at("C5"))]);
        assert_eq!(edited.sheet(0).expect("Data").value(at("B1")), before, "a column range does not read C5");
        let mut whole = edited.clone();
        Calc::new().recalc_all(&mut whole);
        assert_eq!(all_values(&edited), all_values(&whole), "the wide range answers through its moved index");

        // The deletion takes the two lines back: the intervals shrink with the cells.
        let mut back = with_lines(&edited, 2, 2, false);
        rewrite_other_sheets(&mut back, "Data", 2, 2, false);
        assert!(calc.restructure(&mut back, Edit::Lines { sheet: 0, axis: Axis::Rows, at: 2, count: 2, insert: false }));
        let mut whole = back.clone();
        Calc::new().recalc_all(&mut whole);
        assert_eq!(all_values(&back), all_values(&whole), "the deletion leaves what a whole recalculation gives");
        assert_eq!(
            calc.graph.precedents_of((1, at("A1"))),
            vec![Area { sheet: 0, range: RangeRef::new(at("A2"), at("A5")) }],
            "the cross-sheet range shrinks back with the deletion"
        );
        // The old A3 is A3 again, and editing it still reaches the formulas.
        back.sheet_mut(0).expect("Data").cells.set(at("A3"), Cell::value(Value::Number(50.0)));
        calc.cells_changed(&mut back, &[(0, at("A3"))]);
        let mut whole = back.clone();
        Calc::new().recalc_all(&mut whole);
        assert_eq!(all_values(&back), all_values(&whole), "an edit after the deletion reaches the formulas");
    }

    /// A multi-area delete and a column block move follow the graph: each leaves the values a whole
    /// The counters a column move's graph patch reports: moved nodes whose first two precedent
    /// areas were mapped in the node itself, dependent rows remapped in place, and rows with more
    /// than two readers that kept the set walk.
    fn assert_column_move_keeps_rows_inline(inline_areas: usize, inline_deps: usize, heap_deps: usize, inline_rows: usize) {
        assert!(
            inline_areas > 0,
            "a column move maps the moved nodes' first two precedent areas in the node itself instead of chasing a heap allocation"
        );
        assert!(inline_deps > 0, "a column move remaps one- and two-key dependent rows in place instead of rebuilding a hash set per row");
        assert!(heap_deps >= 1, "a row with more than two readers keeps the set remap");
        assert!(
            inline_rows > 0,
            "the column move patches the edited sheet's rows in place in the node map, keeping their short formula lists inline"
        );
    }

    /// recalculation gives, the keys move where the cells went, and a precedent that crosses the
    /// edge of a moved block is resolved again from the workbook rather than guessed.
    #[test]
    fn a_multi_area_delete_and_a_column_move_follow_the_graph() {
        use super::Edit;
        use gridcraft_formula::adjust::{Axis, Edit as Rewrite};
        use std::sync::Arc;
        let at = |s: &str| CellRef::parse(s).expect("a cell");

        let mut wb = Workbook::new();
        wb.sheets[0] = Arc::new(gridcraft_model::Sheet::new("Data"));
        {
            let sheet = wb.sheet_mut(0).expect("Data");
            for row in 0..10u32 {
                sheet.cells.set(CellRef::new(row, 0), Cell::value(Value::Number(f64::from(row + 1))));
            }
            sheet.cells.set(at("B1"), Cell::formula(Formula::new("=A1+A8")));
            sheet.cells.set(at("B2"), Cell::formula(Formula::new("=SUM(A2:A9)")));
            sheet.cells.set(at("B3"), Cell::formula(Formula::new("=A6")));
            sheet.cells.set(at("B4"), Cell::formula(Formula::new("=A3")));
            sheet.cells.set(at("B5"), Cell::formula(Formula::new("=A10")));
        }
        let mut calc = Calc::new();
        calc.recalc_all(&mut wb);

        // Rows 6 and 8 (1-based) go, the last area first as the command records them.
        let areas = [(7u32, 1u32), (5, 1)];
        let mut edited = wb.clone();
        {
            let sheet = edited.sheet_mut(0).expect("Data");
            sheet.cells.delete_rows(&[(5, 1), (7, 1)]);
            for &(line, count) in &areas {
                sheet.shift_features(Axis::Rows, line, count, false);
            }
        }
        let edits: Vec<Rewrite> = areas.iter().map(|&(line, count)| Rewrite::Delete { axis: Axis::Rows, at: line, count }).collect();
        edited.rewrite_refs_many("Data", &edits).expect("the rewrite");
        super::graph::take_cell_rows_mapped();
        super::graph::take_row_line_rows();
        super::graph::take_row_line_dep_maps();
        assert!(
            calc.restructure(&mut edited, Edit::LineAreas { sheet: 0, axis: Axis::Rows, areas: areas.to_vec(), insert: false }),
            "the graph follows a multi-area delete"
        );
        assert_row_line_path();
        let mut whole = edited.clone();
        Calc::new().recalc_all(&mut whole);
        assert_eq!(all_values(&edited), all_values(&whole), "the multi-area delete leaves what a whole recalculation gives");
        let value = |wb: &Workbook, cell: &str| wb.sheet(0).map(|s| s.value(at(cell)));
        assert_eq!(value(&edited, "B1"), Some(Value::Error(gridcraft_core::CellError::Ref)), "a reference into a deleted area is `#REF!`");
        assert_eq!(value(&edited, "B2"), Some(Value::Number(30.0)), "the sum lost only the deleted values");
        assert_eq!(value(&edited, "B3"), Some(Value::Error(gridcraft_core::CellError::Ref)), "the cell the formula read is gone");
        assert_eq!(value(&edited, "B4"), Some(Value::Number(3.0)), "a reference between the areas keeps its cell");
        assert_eq!(value(&edited, "B5"), Some(Value::Number(10.0)), "a reference past both areas moved by both");

        // `sheet.moveColumns` records making room at `before`, moving the block and closing the
        // hole; the net is the block's permutation of the columns.
        let mut wb = Workbook::new();
        wb.sheets[0] = Arc::new(gridcraft_model::Sheet::new("Data"));
        {
            let sheet = wb.sheet_mut(0).expect("Data");
            for col in 0..6u32 {
                sheet.cells.set(CellRef::new(0, col), Cell::value(Value::Number(f64::from(col + 1))));
            }
            for (row, text) in ["=B1", "=D1", "=SUM(B1:D1)", "=E1", "=A1", "=C1", "=A1", "=A1"].iter().enumerate() {
                sheet.cells.set(CellRef::new(2 + row as u32, 6), Cell::formula(Formula::new(text)));
            }
            sheet.cells.set(at("B3"), Cell::formula(Formula::new("=D1")));
        }
        let mut calc = Calc::new();
        calc.recalc_all(&mut wb);

        let (from, count, before) = (1u32, 2u32, 4u32);
        let moved_from = if before <= from { from + count } else { from };
        let final_start = if before > from { before - count } else { before };
        let source = RangeRef::cols(moved_from, moved_from + count - 1);
        let mut moved = wb.clone();
        moved.sheet_mut(0).expect("Data").cells.shift_cols(before, i64::from(count));
        let cells = moved.sheet_mut(0).expect("Data").take_cells(source);
        {
            let sheet = moved.sheet_mut(0).expect("Data");
            for (cell, value) in cells {
                sheet.cells.set(CellRef::new(cell.row, before + (cell.col - moved_from)), value);
            }
        }
        moved.sheet_mut(0).expect("Data").cells.shift_cols(moved_from + count, -i64::from(count));
        let edits = [
            Rewrite::Insert { axis: Axis::Cols, at: before, count },
            Rewrite::Move { from: source, to_row: 0, to_col: before },
            Rewrite::Delete { axis: Axis::Cols, at: moved_from, count },
        ];
        moved.rewrite_refs_many("Data", &edits).expect("the rewrite");
        super::graph::take_cell_rows_mapped();
        super::graph::take_remap_sets();
        super::graph::take_inline_area_maps();
        super::graph::take_inline_dep_maps();
        super::graph::take_heap_dep_maps();
        super::graph::take_block_node_direct_inserts();
        super::graph::take_block_dep_maps();
        super::graph::take_inline_row_cols();
        super::graph::take_block_row_rotations();
        assert!(calc.restructure(&mut moved, Edit::MoveColumns { sheet: 0, from, count, to: final_start }), "the graph follows a column move");
        assert!(super::graph::take_block_dep_maps() > 0, "a column move remaps each precedent column's dependent rows as one contiguous block walk");
        assert_eq!(
            super::graph::take_cell_rows_mapped(),
            0,
            "a column move carries each precedent column's row map whole instead of mapping its rows"
        );
        assert_eq!(
            super::graph::take_remap_sets(),
            0,
            "a column move remaps each dependent set through the block permutation, not the generic key walk"
        );
        assert_column_move_keeps_rows_inline(
            super::graph::take_inline_area_maps(),
            super::graph::take_inline_dep_maps(),
            super::graph::take_heap_dep_maps(),
            super::graph::take_inline_row_cols(),
        );
        assert_eq!(
            super::graph::take_block_node_direct_inserts(),
            1,
            "the moved formula node goes straight back into the node map from the extraction, without a staging list"
        );
        let _ = super::graph::take_block_row_rotations();
        let mut whole = moved.clone();
        Calc::new().recalc_all(&mut whole);
        assert_eq!(all_values(&moved), all_values(&whole), "the column move leaves what a whole recalculation gives");
        // A, D, B, C, E, F: the moved columns landed at C:D, D moved to B.
        let value = |wb: &Workbook, cell: &str| wb.sheet(0).map(|s| s.value(at(cell)));
        assert_eq!(value(&moved, "G3"), Some(Value::Number(2.0)), "a reference to a moved column follows it");
        assert_eq!(value(&moved, "G4"), Some(Value::Number(4.0)), "a reference to a displaced column follows it");
        assert_eq!(value(&moved, "G5"), Some(Value::Number(4.0)), "a range across the block's edge is resolved again");
        assert_eq!(value(&moved, "G6"), Some(Value::Number(5.0)), "a reference outside the window keeps its cell");
        assert_eq!(value(&moved, "G7"), Some(Value::Number(1.0)), "a reference left of the window keeps its cell");
        assert_eq!(value(&moved, "G8"), Some(Value::Number(3.0)), "a reference inside the block follows the block");
        assert_eq!(value(&moved, "C3"), Some(Value::Number(4.0)), "a formula inside the block moved with it and follows D");
        // An edit after the move finds the formula through the moved reverse index: the unchanged
        // cell G3 reads the column that moved into C.
        moved.sheet_mut(0).expect("Data").cells.set(at("C1"), Cell::value(Value::Number(7.0)));
        calc.cells_changed(&mut moved, &[(0, at("C1"))]);
        assert_eq!(value(&moved, "G3"), Some(Value::Number(7.0)), "a formula whose key stayed still reads the moved cell");
    }

    /// A row holding formulas in both segments of a column move's window finds its columns in the
    /// new order: the window rotates into place instead of sorting the row's nodes, and the row
    /// still answers an edit through the moved reverse index after the move.
    #[test]
    fn a_column_move_rotates_a_dense_formula_row_into_order() {
        use super::Edit;
        use gridcraft_formula::adjust::{Axis, Edit as Rewrite};
        use std::sync::Arc;

        let at = |s: &str| CellRef::parse(s).unwrap();
        let mut wb = Workbook::new();
        wb.sheets[0] = Arc::new(gridcraft_model::Sheet::new("Data"));
        let sheet = wb.sheet_mut(0).expect("Data");
        for col in 0..8u32 {
            sheet.cells.set(CellRef::new(0, col), Cell::value(Value::Number(f64::from(col + 1))));
        }
        // Seven formulas on one row: two in the moved block (B:C) and five in the displaced
        // columns (D:G), so the row's window has both segments and the row outgrows the inline
        // list into the heap form; H stays outside the window.
        for (col, formula) in [(1, "=A1"), (2, "=B1"), (3, "=C1"), (4, "=D1"), (5, "=E1"), (6, "=F1"), (7, "=G1")] {
            sheet.cells.set(CellRef::new(1, col), Cell::formula(Formula::new(formula)));
        }
        let mut calc = Calc::new();
        calc.recalc_all(&mut wb);

        let (from, count, before) = (1u32, 2u32, 5u32);
        let final_start = before - count;
        let source = RangeRef::cols(from, from + count - 1);
        let mut moved = wb.clone();
        moved.sheet_mut(0).expect("Data").cells.shift_cols(before, i64::from(count));
        let cells = moved.sheet_mut(0).expect("Data").take_cells(source);
        {
            let sheet = moved.sheet_mut(0).expect("Data");
            for (cell, value) in cells {
                sheet.cells.set(CellRef::new(cell.row, before + (cell.col - from)), value);
            }
        }
        moved.sheet_mut(0).expect("Data").cells.shift_cols(from + count, -i64::from(count));
        let edits = [
            Rewrite::Insert { axis: Axis::Cols, at: before, count },
            Rewrite::Move { from: source, to_row: 0, to_col: before },
            Rewrite::Delete { axis: Axis::Cols, at: from, count },
        ];
        moved.rewrite_refs_many("Data", &edits).expect("the rewrite");
        super::graph::take_block_row_rotations();
        assert!(calc.restructure(&mut moved, Edit::MoveColumns { sheet: 0, from, count, to: final_start }), "the graph follows a column move");
        assert!(
            super::graph::take_block_row_rotations() > 0,
            "a moved row's window rotates into its new column order instead of sorting the row's nodes"
        );
        let mut whole = moved.clone();
        Calc::new().recalc_all(&mut whole);
        assert_eq!(all_values(&moved), all_values(&whole), "the column move leaves what a whole recalculation gives");
        // The moved block (B, C) lands at D:E; the displaced columns land at B:C and F; G, H stay.
        for cell in ["B2", "C2", "D2", "E2", "F2", "G2", "H2"] {
            let formula = moved.sheet(0).and_then(|s| s.cell(at(cell))).and_then(|c| c.formula.clone());
            assert!(formula.is_some(), "{cell} still holds its formula");
        }
        // A1's reader moved with its formula from B2 to D2.
        assert_eq!(moved.sheet(0).expect("Data").value(at("D2")), Value::Number(1.0), "the formula follows its library after the row rotated");
        moved.sheet_mut(0).expect("Data").cells.set(at("A1"), Cell::value(Value::Number(42.0)));
        calc.cells_changed(&mut moved, &[(0, at("A1"))]);
        assert_eq!(moved.sheet(0).expect("Data").value(at("D2")), Value::Number(42.0), "a moved formula reads the edited cell after the row rotated");
    }

    /// The inline precedent areas keep their order and the dynamic-formula bit across a retain,
    /// and a large column move patches its rows and precedent maps across workers instead of on
    /// the calling thread; the document still matches a whole recalculation and the moved reverse
    /// index still answers an edit.
    #[test]
    fn a_large_column_move_patches_its_rows_across_workers() {
        use super::Edit;
        use crate::eval::Area;
        use gridcraft_formula::adjust::Edit as Rewrite;
        use std::sync::Arc;
        let at = |s: &str| CellRef::parse(s).expect("a cell");

        // Compact precedent areas: one and two inline, the dynamic bit on the variant, and the
        // heap form `From<Vec>` keeps for more than two areas.
        {
            use super::graph::Areas;
            let a = Area { sheet: 0, range: RangeRef::new(CellRef::new(0, 0), CellRef::new(0, 0)) };
            let b = Area { sheet: 0, range: RangeRef::new(CellRef::new(1, 0), CellRef::new(1, 0)) };
            let mut empty: Areas = Vec::new().into();
            assert_eq!(empty.len(), 0);
            assert!(empty.is_inline());
            assert!(!empty.is_dynamic());
            empty.set_dynamic(true);
            assert!(empty.is_dynamic());
            let mut one: Areas = vec![a].into();
            assert_eq!(&*one, &[a]);
            assert!(one.is_inline());
            let mut two: Areas = vec![a, b].into();
            assert!(two.is_inline());
            two.set_dynamic(true);
            assert!(two.is_dynamic());
            assert_eq!(&*two, &[a, b], "the dynamic flag does not reorder the areas");
            two.retain_mut(|area| *area == b);
            assert_eq!(&*two, &[b], "a retained two-area node lands in the one-area form");
            assert!(two.is_dynamic());
            assert!(two.is_inline());
            one.set_dynamic(true);
            assert!(one.is_dynamic());
            one.set_dynamic(false);
            assert!(!one.is_dynamic());
            let mut many: Areas = vec![a, b, a].into();
            assert!(!many.is_inline());
            many.set_dynamic(true);
            assert!(many.is_dynamic());
            many.retain_mut(|area| *area == a);
            assert_eq!(many.len(), 2, "the heap area list keeps its entries and its form");
            assert!(many.is_dynamic());
            assert!(!many.is_inline());
        }

        // Enough formulas (4 800) to take the worker path for the row patch and the precedent maps.
        let rows = 1_200u32;
        let mut wb = Workbook::new();
        wb.sheets[0] = Arc::new(gridcraft_model::Sheet::new("Data"));
        {
            let sheet = wb.sheet_mut(0).expect("Data");
            for row in 1..=rows {
                let r = row;
                sheet.cells.set(CellRef::new(r, 1), Cell::value(Value::Number(f64::from(r))));
                sheet.cells.set(CellRef::new(r, 2), Cell::formula(Formula::new(&format!("=B{}*1.1", r + 1))));
                sheet.cells.set(CellRef::new(r, 4), Cell::formula(Formula::new(&format!("=C{}-B{}", r + 1, r + 1))));
                sheet.cells.set(CellRef::new(r, 5), Cell::value(Value::Number(f64::from(r % 97))));
                sheet.cells.set(CellRef::new(r, 6), Cell::formula(Formula::new(&format!("=F{}*2", r + 1))));
                sheet.cells.set(CellRef::new(r, 8), Cell::value(Value::Number(f64::from(r) * 0.5)));
                sheet.cells.set(CellRef::new(r, 9), Cell::formula(Formula::new(&format!("=I{}+1", r + 1))));
            }
        }
        let mut calc = Calc::new();
        calc.recalc_all(&mut wb);

        let (from, count, before) = (1u32, 2u32, 8u32);
        let to = before - count;
        let mut moved = wb.clone();
        moved.sheet_mut(0).expect("Data").cells.move_cols(from, count, to);
        moved.rewrite_refs_many("Data", &[Rewrite::MoveColumns { from, count, before }]).expect("the rewrite");
        let _ = super::graph::take_block_patch_parallel_chunks();
        assert!(calc.restructure(&mut moved, Edit::MoveColumns { sheet: 0, from, count, to }), "the graph follows the large column move");
        assert!(super::graph::take_block_patch_parallel_chunks() > 0, "a large column move patches its row chunks across workers");
        let mut whole = moved.clone();
        Calc::new().recalc_all(&mut whole);
        assert_eq!(all_values(&moved), all_values(&whole), "the parallel patch leaves what a whole recalculation gives");

        // An edit after the move reaches the moved formula through the remapped precedent map:
        // F (column 5) lands at D (column 3), and the formula that read it moved to E (column 4).
        let read = at("E2");
        assert_eq!(moved.sheet(0).expect("Data").value(read), Value::Number(2.0), "row 2 reads the moved factor column");
        moved.sheet_mut(0).expect("Data").cells.set(at("D2"), Cell::value(Value::Number(42.0)));
        calc.cells_changed(&mut moved, &[(0, at("D2"))]);
        assert_eq!(
            moved.sheet(0).expect("Data").value(read),
            Value::Number(84.0),
            "the reverse index points the moved formula at its moved precedent"
        );
    }

    /// A sheet move re-indexes the graph's sheets: the same cells under their new sheet numbers
    /// point at each other, and the values follow an edit across the move.
    #[test]
    fn a_sheet_move_shifts_the_reverse_index() {
        use super::Edit;
        use std::sync::Arc;

        let at = |s: &str| CellRef::parse(s).unwrap();
        let mut wb = Workbook::new();
        wb.sheets[0] = Arc::new(gridcraft_model::Sheet::new("Data"));
        wb.sheets.push(Arc::new(gridcraft_model::Sheet::new("Calc")));
        wb.sheet_mut(0).expect("Data").cells.set(at("A1"), Cell::value(Value::Number(5.0)));
        wb.sheet_mut(1).expect("Calc").cells.set(at("A1"), Cell::formula(Formula::new("=Data!A1")));
        let mut calc = Calc::new();
        calc.recalc_all(&mut wb);

        // Calc moves in front of Data: the formula changes sheet, its precedent changes index.
        wb.sheets.swap(0, 1);
        assert!(calc.restructure(&mut wb, Edit::SheetMoved { from: 1, to: 0 }));
        assert_eq!(wb.sheet(0).expect("Calc").value(at("A1")), Value::Number(5.0), "a move keeps the values");
        wb.sheet_mut(1).expect("Data").cells.set(at("A1"), Cell::value(Value::Number(9.0)));
        calc.cells_changed(&mut wb, &[(1, at("A1"))]);
        assert_eq!(wb.sheet(0).expect("Calc").value(at("A1")), Value::Number(9.0), "the dependent moved with the formula");
    }

    /// One changed cell on a sheet with many small spills does not index them just because the
    /// batch (mostly on another sheet) is large; the sheet's own share of the batch decides.
    #[test]
    fn the_spill_index_is_chosen_from_the_sheets_own_changed_cells() {
        let small: Vec<RangeRef> = (0..1_000).map(|i| RangeRef::new(CellRef::new(i * 3, 0), CellRef::new(i * 3 + 2, 0))).collect();
        // Same areas, same batch of 5000: indexed when 5000 of them are on the sheet, walked when 1 is.
        assert!(index_spills(5_000, 5_000, small.iter()));
        assert!(!index_spills(5_000, 1, small.iter()));
        // Not a paste, or nothing to index: never.
        assert!(!index_spills(16, 16, small.iter()));
        assert!(!index_spills(5_000, 5_000, [].iter()));
    }

    #[test]
    fn trim_references_skip_the_dense_grid_for_sparse_stored_values() {
        use crate::eval::{Area, Ev, Evaluator};
        use gridcraft_core::CellError;
        use gridcraft_model::StyleId;

        let mut wb = Workbook::new();
        let sh = wb.sheet_mut(0).unwrap();
        let at = |s: &str| CellRef::parse(s).unwrap();
        sh.set_cell(at("C3"), Cell::value(Value::Number(0.0)));
        let mut cached = Cell::formula(Formula::new("\"\""));
        cached.value = Value::text("");
        sh.set_cell(at("N39999"), cached);
        sh.set_cell(at("Q40001"), Cell::styled(Value::Empty, StyleId(1)));
        // These cells keep the sheet's used extent wide and tall without being in the trim range.
        sh.set_cell(at("Q1"), Cell::value(Value::Number(1.0)));
        sh.set_cell(at("A40001"), Cell::value(Value::Number(1.0)));

        let exprs = HashMap::default();
        let mut rng = 1u64;
        let mut host = PassHost::new(&wb, &exprs, &mut rng, 0.0);
        let mut ev = Evaluator::new(&mut host, 0, at("S1"));
        for (src, expected) in [("B2.:.Q40001", "C3:N39999"), ("TRIMRANGE(B2:Q40001,1,2)", "B3:N40001")] {
            let expr = gridcraft_formula::parse(src).unwrap();
            let result = ev.eval(&expr);
            let area = Area { sheet: 0, range: RangeRef::parse(expected).unwrap() };
            assert!(matches!(&result, Ev::R(areas) if areas.as_slice() == [area]), "{src}: {result:?}");
        }
        let blank = gridcraft_formula::parse("TRIMRANGE(O2:Q40001)").unwrap();
        assert!(matches!(ev.eval(&blank), Ev::V(Value::Error(CellError::Calc))));
        assert_eq!(host.materialized_range_cells, 0, "bounds reads must not allocate a dense grid");
    }

    #[test]
    fn trim_range_includes_a_spill_from_outside_the_block() {
        use crate::eval::Evaluator;

        let mut wb = Workbook::new();
        let sh = wb.sheet_mut(0).unwrap();
        let at = |s: &str| CellRef::parse(s).unwrap();
        let anchor = (0, at("C1"));
        let target = at("I1");
        let source = Formula::new("SEQUENCE(2,5)");
        let consumer = Formula::new("COLUMNS(TRIMRANGE(C2:G4))");
        sh.set_cell(anchor.1, Cell::formula(source));
        sh.set_cell(target, Cell::formula(consumer));
        // Extend the read area before the new spill has been committed to the sheet.
        sh.set_cell(at("H5"), Cell::value(Value::Number(1.0)));

        let expr_at = |cell: CellRef| -> &gridcraft_formula::Expr {
            wb.sheet(0).and_then(|s| s.cell(cell)).and_then(|c| c.formula.as_ref()).and_then(|f| f.expr_ref()).expect("formula tree")
        };
        let exprs = [(anchor, expr_at(anchor.1)), ((0, target), expr_at(target))].into_iter().collect();
        let mut rng = 1u64;
        let mut host = PassHost::new(&wb, &exprs, &mut rng, 0.0);
        host.calculate(anchor);
        host.calculate((0, target));
        assert_eq!(host.results.get(&(0, target)), Some(&Value::Number(5.0)), "new spill in the current pass");

        Calc::new().recalc_all(&mut wb);
        let exprs = HashMap::default();
        let mut host = PassHost::new(&wb, &exprs, &mut rng, 0.0);
        let consumer = gridcraft_formula::parse("COLUMNS(TRIMRANGE(C2:G4))").unwrap();
        let result = Evaluator::new(&mut host, 0, target).value(&consumer);
        assert_eq!(result, Value::Number(5.0), "stored spill from a completed recalculation");
    }

    /// A 1,000 x 1,000 Python result laid out from A1 in a pass, with the same values already
    /// spilled on the sheet from the last calculation, as a full recalculation finds them.
    fn big_python_spill() -> (Workbook, HashMap<Key, Value>) {
        let n = 1_000usize;
        let data: Vec<Value> = (0..n * n).map(|i| Value::Number(i as f64)).collect();
        let array = gridcraft_core::Array::new(n, n, data.clone()).unwrap();
        let mut wb = Workbook::new();
        let sh = wb.sheet_mut(0).unwrap();
        let anchor = CellRef::new(0, 0);
        let py = gridcraft_model::PyCode::new("big");
        sh.set_cell(anchor, Cell { value: Value::Number(0.0), py: Some(std::sync::Arc::new(py)), ..Cell::default() });
        let area = RangeRef::new(anchor, CellRef::new(n as u32 - 1, n as u32 - 1));
        sh.spill_ranges.insert(anchor, area);
        for (i, c) in area.iter().enumerate().skip(1) {
            sh.spill.insert(c, data[i].clone());
        }
        let mut python = HashMap::default();
        python.insert((0, anchor), Value::Array(std::sync::Arc::new(array)));
        (wb, python)
    }

    #[test]
    fn a_read_beside_a_large_spill_walks_none_of_it() {
        let (wb, python) = big_python_spill();
        let exprs = HashMap::default();
        let mut rng = 1u64;
        let mut host = PassHost::new(&wb, &exprs, &mut rng, 0.0).with_python(python);
        assert_eq!(host.cell_value(0, CellRef::new(0, 0)), Value::Number(0.0));
        // Beside the spill (column ALM, the 1,001st), over the rows it covers.
        let beside = RangeRef::parse("ALM1:ALM1000").unwrap();
        host.spill_visits = 0;
        assert!(host.range_values(0, beside).iter().all(Value::is_empty));
        assert!(host.visit_range(0, beside, &mut |_| true), "a disjoint read takes the fast path");
        assert_eq!(host.spill_visits, 0, "nothing of the spill is walked");
        // A read inside it still sees the spilled values, walking only the cells it reads.
        let inside = RangeRef::parse("B2:C3").unwrap();
        host.spill_visits = 0;
        assert_eq!(host.range_values(0, inside), [1_001.0, 1_002.0, 2_001.0, 2_002.0].map(Value::Number).to_vec());
        assert!(host.spill_visits <= 8, "{}", host.spill_visits);
        assert!(!host.visit_range(0, inside, &mut |_| true), "an overlapping read leaves the block to range_values");
    }

    /// A Python array laid out in this pass is seen by the indexed readers, whether the sheet
    /// has no spill from before or an older, smaller one.
    #[test]
    fn a_python_spill_found_in_the_pass_is_read_through_the_index() {
        for stale in [false, true] {
            let mut wb = Workbook::new();
            let sh = wb.sheet_mut(0).unwrap();
            let anchor = CellRef::new(0, 0);
            let py = gridcraft_model::PyCode::new("grid");
            sh.set_cell(anchor, Cell { value: Value::Number(0.0), py: Some(std::sync::Arc::new(py)), ..Cell::default() });
            if stale {
                // The last calculation spilled a 2 x 2 block of 100s.
                sh.spill_ranges.insert(anchor, RangeRef::new(anchor, CellRef::new(1, 1)));
                for c in RangeRef::new(anchor, CellRef::new(1, 1)).iter().skip(1) {
                    sh.spill.insert(c, Value::Number(100.0));
                }
            }
            let data: Vec<Value> = (1..=9).map(|i| Value::Number(f64::from(i))).collect();
            let array = gridcraft_core::Array::new(3, 3, data).unwrap();
            let mut python = HashMap::default();
            python.insert((0, anchor), Value::Array(std::sync::Arc::new(array)));
            let exprs = HashMap::default();
            let mut rng = 1u64;
            let mut host = PassHost::new(&wb, &exprs, &mut rng, 0.0).with_python(python);
            assert_eq!(host.cell_value(0, anchor), Value::Number(1.0));
            let all = RangeRef::parse("A1:C3").unwrap();
            let sum: f64 = host.range_values(0, all).iter().map(|v| if let Value::Number(n) = v { *n } else { 0.0 }).sum();
            assert_eq!(sum, 45.0, "stale={stale}: a SUM over the new 3 x 3 spill reads all of it");
            assert_eq!(host.cell_value(0, CellRef::new(2, 2)), Value::Number(9.0), "stale={stale}");
            assert!(!host.visit_range(0, all, &mut |_| true), "stale={stale}: the new spill leaves the block to range_values");
        }
    }

    #[test]
    fn intervals_match_a_linear_scan() {
        let mut iv: Intervals<u32> = Intervals::default();
        let mut model: Vec<(u32, u32, u32)> = Vec::new();
        let mut s = 0x9E37_79B9_7F4A_7C15;
        for step in 0..20_000u32 {
            let roll = rng(&mut s) % 10;
            if roll < 6 || model.is_empty() {
                let r0 = (rng(&mut s) % 500) as u32;
                let r1 = r0 + (rng(&mut s) % 40) as u32;
                if !model.contains(&(r0, r1, step)) {
                    iv.insert(r0, r1, step);
                    model.push((r0, r1, step));
                }
            } else {
                let i = (rng(&mut s) % model.len() as u64) as usize;
                let (r0, r1, t) = model.swap_remove(i);
                iv.remove(r0, r1, t);
                if roll == 9 {
                    // Removed and put back before the next merge.
                    iv.insert(r0, r1, t);
                    model.push((r0, r1, t));
                }
            }
            if rng(&mut s).is_multiple_of(50) {
                iv.settle();
            }
            if step.is_multiple_of(97) {
                let a = (rng(&mut s) % 560) as u32;
                let b = a + (rng(&mut s) % 30) as u32;
                let mut want: Vec<u32> = model.iter().filter(|(r0, r1, _)| *r0 <= b && *r1 >= a).map(|(_, _, t)| *t).collect();
                want.sort_unstable();
                assert_eq!(found(&iv, a, b), want, "rows {a}..={b} at step {step}");
            }
        }
        iv.settle();
        for row in 0..560 {
            let mut want: Vec<u32> = model.iter().filter(|(r0, r1, _)| *r0 <= row && row <= *r1).map(|(_, _, t)| *t).collect();
            want.sort_unstable();
            assert_eq!(found(&iv, row, row), want, "row {row}");
        }
        for (r0, r1, t) in std::mem::take(&mut model) {
            iv.remove(r0, r1, t);
        }
        iv.settle();
        assert!(iv.is_empty());
    }

    #[test]
    fn interval_queries_cost_log_n_plus_matches() {
        // 40k one-row ranges (like =SUM(E1:J1) down a column) and 1k ranges over everything:
        // a point query visits O(log n) tree nodes per match, not every range in the column.
        let n = 40_000u32;
        let mut iv: Intervals<u32> = Intervals::default();
        for r in 0..n {
            iv.insert(r, r, r);
        }
        for t in 0..1_000 {
            iv.insert(0, n, n + t);
        }
        iv.settle();
        let mut worst = 0;
        for row in (0..n).step_by(7) {
            let mut k = 0;
            let visited = iv.query(row, row, &mut |_| k += 1);
            assert_eq!(k, 1_001);
            worst = worst.max(visited);
        }
        // 1,001 matches in a tree of depth 16: well under 4 nodes per match plus the path.
        assert!(worst < 4 * 1_001 + 64, "visited {worst} nodes");
        let mut k = 0;
        let visited = iv.query(n + 1, n + 5, &mut |_| k += 1);
        assert_eq!(k, 0);
        assert!(visited < 64, "visited {visited} nodes for no match");
    }

    #[test]
    fn untaken_queries_list_each_interval_once_in_all() {
        // 1,000 ranges over every row of 5,000: point queries at every row used to list all 1,000
        // each time (5 million matches); sharing `taken`, each range is listed once in all.
        let n = 5_000u32;
        let mut iv: Intervals<u32> = Intervals::default();
        for t in 0..1_000 {
            iv.insert(0, n, t);
        }
        for r in 0..n {
            iv.insert(r, r, 10_000 + r);
        }
        iv.settle();
        let mut taken = Vec::new();
        let mut listed = Vec::new();
        for row in 0..=n + 3 {
            iv.query_untaken(row, row, &mut taken, &mut |t| {
                listed.push(*t);
                true
            });
        }
        listed.sort_unstable();
        let want: Vec<u32> = (0..1_000).chain(10_000..10_000 + n).collect();
        assert_eq!(listed, want);
        // An entry the caller declines is offered again.
        let mut taken = Vec::new();
        let mut offered = 0;
        for _ in 0..3 {
            iv.query_untaken(7, 7, &mut taken, &mut |t| {
                if *t == 10_007 {
                    offered += 1;
                }
                *t != 10_007
            });
        }
        assert_eq!(offered, 3);
    }

    #[test]
    fn dirty_closure_matches_a_walk_of_every_cell() {
        // Random formulas over single cells, narrow ranges and wide (over 64 columns) ranges, some
        // removed or left unsettled: the closure equals the one found by listing every dependent
        // of every changed cell, area cells included, as before `taken` and areas existed.
        use super::{HashSet, Node};
        use crate::eval::Area;
        use std::collections::VecDeque;
        let mut s = 0x2545_F491_4F6C_DD1D;
        for case in 0..40 {
            let mut wb = Workbook::new();
            let mut calc = Calc::new();
            let pick = |s: &mut u64, n: u64| (rng(s) % n) as u32;
            let mut keys: Vec<Key> = Vec::new();
            for _ in 0..300 {
                let k = (0, CellRef::new(pick(&mut s, 120), pick(&mut s, 150)));
                let mut areas = Vec::new();
                for _ in 0..1 + pick(&mut s, 3) {
                    let start = CellRef::new(pick(&mut s, 120), pick(&mut s, 150));
                    let end = match pick(&mut s, 3) {
                        0 => start,
                        1 => CellRef::new(start.row + pick(&mut s, 40), start.col + pick(&mut s, 5)),
                        _ => CellRef::new(start.row + pick(&mut s, 20), start.col + 65 + pick(&mut s, 30)),
                    };
                    areas.push(Area { sheet: 0, range: RangeRef::new(start, end) });
                }
                if let Some(sh) = wb.sheet_mut(0) {
                    sh.cells.set(k.1, Cell::formula(Formula::new("=1")));
                }
                calc.graph.insert(k, Node::new(areas.into(), false, false));
                keys.push(k);
                if rng(&mut s).is_multiple_of(7) {
                    calc.graph.settle();
                }
            }
            for _ in 0..30 {
                let k = keys[(rng(&mut s) % keys.len() as u64) as usize];
                calc.graph.remove(k);
                if let Some(sh) = wb.sheet_mut(0) {
                    sh.cells.remove(k.1);
                }
            }
            if case % 2 == 0 {
                calc.graph.settle();
            }
            let seeds: Vec<Key> = (0..1 + pick(&mut s, 25)).map(|_| (0, CellRef::new(pick(&mut s, 140), pick(&mut s, 220)))).collect();
            let areas: Vec<(usize, RangeRef)> = (0..pick(&mut s, 3))
                .map(|_| {
                    let start = CellRef::new(pick(&mut s, 120), pick(&mut s, 150));
                    (0, RangeRef::new(start, CellRef::new(start.row + pick(&mut s, 30), start.col + pick(&mut s, 80))))
                })
                .collect();
            let got: HashSet<Key> = calc.dirty_closure(&wb, &seeds, &areas).into_iter().collect();
            // The walk before: every area cell is a seed, and every cell lists all its dependents.
            let mut all = seeds.clone();
            for (si, r) in &areas {
                all.extend(r.iter().map(|c| (*si, c)));
            }
            let mut want: HashSet<Key> = HashSet::default();
            let mut queue: VecDeque<Key> = VecDeque::new();
            let mut deps = Vec::new();
            for k in &all {
                if calc.graph.nodes.contains_key(k) && want.insert(*k) {
                    queue.push_back(*k);
                }
                deps.clear();
                calc.graph.dependents(k.0, k.1, &mut deps);
                queue.extend(deps.iter().copied().filter(|d| want.insert(*d)));
            }
            while let Some(k) = queue.pop_front() {
                deps.clear();
                calc.graph.dependents(k.0, k.1, &mut deps);
                queue.extend(deps.iter().copied().filter(|d| want.insert(*d)));
            }
            assert_eq!(got, want, "case {case}");
        }
    }

    #[test]
    fn clearing_a_spill_recalculates_formulas_reading_it_once_each() {
        // 300 formulas read the area an anchor spills into; clearing the anchor changes all of it
        // and every one of them is recalculated (they were listed once per spilled cell).
        let mut wb = Workbook::new();
        let mut calc = Calc::new();
        let set = |wb: &mut Workbook, calc: &mut Calc, at: CellRef, input: &str| {
            if let Some(sh) = wb.sheet_mut(0) {
                if input.is_empty() {
                    sh.cells.remove(at);
                } else {
                    sh.cells.set(at, Cell::formula(Formula::new(input)));
                }
            }
            calc.cells_changed(wb, &[(0, at)]);
        };
        set(&mut wb, &mut calc, CellRef::new(0, 0), "=SEQUENCE(2000)");
        for r in 0..300 {
            set(&mut wb, &mut calc, CellRef::new(r, 2), "=COUNT(A1:A2000)");
        }
        assert_eq!(wb.sheet(0).map(|s| s.value(CellRef::new(299, 2))), Some(Value::Number(2000.0)));
        set(&mut wb, &mut calc, CellRef::new(0, 0), "");
        for r in 0..300 {
            assert_eq!(wb.sheet(0).map(|s| s.value(CellRef::new(r, 2))), Some(Value::Number(0.0)), "row {r}");
        }
    }

    /// `rows` rows of six numbers (E:J) and `=SUM(E{r}:J{r})` in K.
    fn sum_rows(rows: u32) -> Workbook {
        let mut wb = Workbook::new();
        if let Some(sh) = wb.sheet_mut(0) {
            for r in 0..rows {
                for c in 4..10 {
                    sh.cells.set(CellRef::new(r, c), Cell::value(Value::Number(f64::from(r % 97 + c))));
                }
                sh.cells.set(CellRef::new(r, 10), Cell::formula(Formula::new(&format!("=SUM(E{0}:J{0})", r + 1))));
            }
        }
        wb
    }

    /// Opening (full recalc), changing every value of a column, and re-entering every formula.
    fn open_and_bulk_edit(rows: u32) -> Duration {
        let mut wb = sum_rows(rows);
        let mut calc = Calc::new();
        let started = gridcraft_core::date::unix_now_ms().unwrap_or(0.0);
        calc.recalc_all(&mut wb);
        let values: Vec<Key> = (0..rows).map(|r| (0, CellRef::new(r, 4))).collect();
        if let Some(sh) = wb.sheet_mut(0) {
            for (_, c) in &values {
                sh.cells.set(*c, Cell::value(Value::Number(1.0)));
            }
        }
        calc.cells_changed(&mut wb, &values);
        let formulas: Vec<Key> = (0..rows).map(|r| (0, CellRef::new(r, 10))).collect();
        calc.cells_changed(&mut wb, &formulas);
        let ended = gridcraft_core::date::unix_now_ms().unwrap_or(started);
        let elapsed = Duration::from_secs_f64((ended - started).max(0.0) / 1000.0);
        let last = wb.sheet(0).map(|s| s.value(CellRef::new(rows - 1, 10)));
        let r = rows - 1;
        assert_eq!(last, Some(Value::Number(f64::from(1 + (5..10).map(|c| r % 97 + c).sum::<u32>()))));
        elapsed
    }

    #[test]
    fn range_formulas_recalc_and_bulk_edit_correctly() {
        // The values behind the timing test below, checked on every run.
        open_and_bulk_edit(500);
    }

    #[test]
    #[ignore = "timing-sensitive; run with --ignored in release"]
    fn recalc_with_range_formulas_scales_linearly() {
        // Each row's SUM reads a range in the same columns. Recalculating on open used to walk
        // every row per range read (the used range), and finding a cell's dependents scanned
        // every range in its column: 4x the rows took 16x the time. Linear is 4x; allow 8x.
        let best = |rows| (0..3).map(|_| open_and_bulk_edit(rows)).min().unwrap_or_default();
        let small = best(5_000);
        let large = best(20_000);
        assert!(large < small * 8 + Duration::from_millis(100), "5k rows {small:?}, 20k rows {large:?}");
    }

    #[test]
    fn range_dependents_after_edits() {
        // Formulas that read ranges, wide ranges and whole columns, found again after edits.
        let mut wb = Workbook::new();
        let mut calc = Calc::new();
        let set = |wb: &mut Workbook, calc: &mut Calc, at: &str, input: &str| {
            let c = CellRef::parse(at).unwrap();
            let cell = if input.starts_with('=') { Cell::formula(Formula::new(input)) } else { Cell::value(Value::Number(input.parse().unwrap())) };
            wb.sheet_mut(0).unwrap().cells.set(c, cell);
            calc.cells_changed(wb, &[(0, c)]);
        };
        let num = |wb: &Workbook, at: &str| {
            let v = wb.sheet(0).unwrap().value(CellRef::parse(at).unwrap());
            v.as_f64().unwrap_or_else(|| panic!("{at} = {v:?}"))
        };
        set(&mut wb, &mut calc, "A1", "1");
        set(&mut wb, &mut calc, "B2", "2");
        set(&mut wb, &mut calc, "CZ3", "3");
        set(&mut wb, &mut calc, "DA5", "=SUM(A1:B2)");
        set(&mut wb, &mut calc, "DA6", "=SUM(A1:CZ3)");
        set(&mut wb, &mut calc, "DA7", "=SUM(B:B)");
        set(&mut wb, &mut calc, "DA8", "=SUM(2:2)");
        assert_eq!((num(&wb, "DA5"), num(&wb, "DA6"), num(&wb, "DA7"), num(&wb, "DA8")), (3.0, 6.0, 2.0, 2.0));
        set(&mut wb, &mut calc, "B2", "20");
        assert_eq!((num(&wb, "DA5"), num(&wb, "DA6"), num(&wb, "DA7"), num(&wb, "DA8")), (21.0, 24.0, 20.0, 20.0));
        // Re-entering a formula with another range drops the old one.
        set(&mut wb, &mut calc, "DA5", "=SUM(A1:A2)");
        set(&mut wb, &mut calc, "B2", "5");
        assert_eq!(num(&wb, "DA5"), 1.0);
        let mut deps = Vec::new();
        calc.graph.dependents(0, CellRef::parse("B2").unwrap(), &mut deps);
        deps.sort_unstable();
        let at = |s: &str| (0, CellRef::parse(s).unwrap());
        assert_eq!(deps, vec![at("DA6"), at("DA7"), at("DA8")]);
        deps.clear();
        calc.graph.dependents_of_range(0, RangeRef::new(CellRef::parse("A1").unwrap(), CellRef::parse("A9").unwrap()), &mut deps);
        deps.sort_unstable();
        deps.dedup();
        assert_eq!(deps, vec![at("DA5"), at("DA6"), at("DA8")]);
        set(&mut wb, &mut calc, "CZ3", "30");
        assert_eq!(num(&wb, "DA6"), 36.0);
        // Ranges on another sheet.
        wb.sheets.push(std::sync::Arc::new(gridcraft_model::Sheet::new("Data")));
        set(&mut wb, &mut calc, "DA9", "=SUM(Data!A1:A3)+SUM(Data!A:CZ)");
        assert_eq!(num(&wb, "DA9"), 0.0);
        wb.sheet_mut(1).unwrap().cells.set(CellRef::parse("A2").unwrap(), Cell::value(Value::Number(4.0)));
        calc.cells_changed(&mut wb, &[(1, CellRef::parse("A2").unwrap())]);
        assert_eq!(num(&wb, "DA9"), 8.0);
        deps.clear();
        calc.graph.dependents(1, CellRef::parse("A2").unwrap(), &mut deps);
        assert_eq!(deps, vec![at("DA9"), at("DA9")]);
    }

    /// A formula at the nesting limit reading thousands of formulas not calculated yet suspends the
    /// evaluations in progress once, not once per formula read.
    #[test]
    fn wide_read_at_the_nesting_limit_suspends_once() {
        const WIDTH: u32 = 3000;
        let mut wb = Workbook::new();
        let put = |wb: &mut Workbook, at: String, text: String| {
            let at = CellRef::parse(&at).unwrap();
            wb.sheet_mut(0).unwrap().cells.set(at, Cell::formula(Formula::new(&text)));
        };
        // A1 reads A2, ..., A64 (the 64th formula deep) reads a wide range of formulas.
        for r in 1..64 {
            put(&mut wb, format!("A{r}"), format!("=A{}+1", r + 1));
        }
        put(&mut wb, "A64".to_string(), format!("=SUM(B1:B{WIDTH})"));
        for r in 1..=WIDTH {
            put(&mut wb, format!("B{r}"), format!("={r}*2"));
        }
        let mut exprs = HashMap::default();
        for (at, cell) in wb.sheet(0).unwrap().cells.iter() {
            if let Some(f) = cell.formula.as_ref() {
                exprs.insert((0, at), f.expr_ref().unwrap());
            }
        }
        let mut rng = 1u64;
        let mut host = PassHost::new(&wb, &exprs, &mut rng, 0.0);
        host.calculate((0, CellRef::parse("A1").unwrap()));
        let total = (WIDTH * (WIDTH + 1)) as f64;
        assert_eq!(host.results.get(&(0, CellRef::parse("A1").unwrap())), Some(&Value::Number(total + 63.0)));
        assert!(host.cycles.is_empty());
        assert!(host.suspensions <= 3, "{} suspensions", host.suspensions);
    }

    /// For tests of `PassHost::visit_range`, which can't be reached from outside this module: the
    /// values it hands over for `range` while the formulas in `pending` (cell, formula) have not been
    /// calculated yet, or `None` when it declines the block.
    pub(crate) fn probe_visit_range(wb: &Workbook, pending: &[(&str, &str)], range: RangeRef) -> Option<Vec<Value>> {
        let mut parsed = Vec::new();
        let mut keys = Vec::new();
        for (at, formula) in pending {
            parsed.push(gridcraft_formula::parse(formula.strip_prefix('=').unwrap_or(formula)).ok()?);
            keys.push((0, CellRef::parse(at)?));
        }
        let exprs = keys.into_iter().zip(parsed.iter()).collect::<HashMap<_, _>>();

        // A cell in `pending` is calculated the first time something reads it, which is the state
        // of a real pass partway through; `visit_range` has to cope with the formulas it reads
        // being calculated under it.
        let mut rng = 1u64;
        let mut host = PassHost::new(wb, &exprs, &mut rng, 0.0);

        let mut seen = Vec::new();
        host.visit_range(0, range, &mut |v| {
            seen.push(v.clone());
            true
        })
        .then_some(seen)
    }
}
