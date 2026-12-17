//! Copy-on-write sparse cell storage.
//!
//! Cells live in bands of 64 rows, each band behind an `Arc`. Cloning a store (an undo snapshot)
//! copies only the band pointers; editing a cell copies just its band.

use std::collections::BTreeMap;
use std::collections::btree_map::Entry;
use std::ops::RangeInclusive;
use std::sync::Arc;

use gridcraft_core::{CellRef, RangeRef};
use serde::{Deserialize, Serialize};

use crate::cell::{Cell, Formula};

const BAND: u32 = 64;

// Cells the store takes out through `take_rows` and puts back through `put_rows` on this thread
// since the last reset. A column move that permutes each row's columns in place leaves both at
// zero; the counter only exists for this crate's tests and the `test-support` feature.
/// The smallest hinted rewrite that is split across workers (a band per worker chunk); below it
/// the thread handoff costs more than the formulas it saves.
pub(crate) const PARALLEL_HINT_MIN: usize = 4096;

/// The widest column-move window whose dense rows gather their cells from one mutable range walk
/// on the stack: a cell window wider than this is rare and keeps the per-column lookups.
const INLINE_WINDOW: usize = 32;

/// The smallest column-move store whose window is split across workers (one chunk of bands per
/// worker); below it the thread handoff costs more than the window saves.
const MOVE_COLS_PARALLEL_MIN: usize = 4096;

#[cfg(any(test, feature = "test-support"))]
thread_local! {
    static ROWS_TAKEN_CELLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static ROWS_PUT_CELLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static CELL_UPDATES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static HINTED_REWRITE_CELLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static MOVE_COLS_IN_PLACE_ROWS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static MOVE_COLS_FUSED_ROWS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static MOVE_COLS_PARALLEL_CHUNKS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static MOVE_COLS_REINSERTED_CELLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static PARALLEL_HINT_CHUNKS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static HINTED_ROW_LOOKUPS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static HINTED_ROW_WALKS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static HINTED_QUEUE_CLAIMS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(any(test, feature = "test-support"))]
fn record_move_cols_in_place(n: usize) {
    MOVE_COLS_IN_PLACE_ROWS.with(|count| count.set(count.get().saturating_add(n)));
}
#[cfg(not(any(test, feature = "test-support")))]
fn record_move_cols_in_place(_: usize) {}

#[cfg(any(test, feature = "test-support"))]
fn record_move_cols_fused(n: usize) {
    MOVE_COLS_FUSED_ROWS.with(|count| count.set(count.get().saturating_add(n)));
}
#[cfg(not(any(test, feature = "test-support")))]
fn record_move_cols_fused(_: usize) {}

#[cfg(any(test, feature = "test-support"))]
fn record_move_cols_chunks(n: usize) {
    MOVE_COLS_PARALLEL_CHUNKS.with(|count| count.set(count.get().saturating_add(n)));
}
#[cfg(not(any(test, feature = "test-support")))]
fn record_move_cols_chunks(_: usize) {}

#[cfg(any(test, feature = "test-support"))]
fn record_move_cols_reinserted(n: usize) {
    MOVE_COLS_REINSERTED_CELLS.with(|count| count.set(count.get().saturating_add(n)));
}
#[cfg(not(any(test, feature = "test-support")))]
fn record_move_cols_reinserted(_: usize) {}

/// Dense rows a column move permuted by rotating its cells among the keys already in its row
/// map (no cell extracted from the tree or inserted back) on this thread since the last reset.
/// Test-support only.
#[cfg(any(test, feature = "test-support"))]
pub fn move_cols_in_place_rows() -> usize {
    MOVE_COLS_IN_PLACE_ROWS.with(std::cell::Cell::get)
}

/// Dense rows a column move rotated through one fused mutable walk of its window (a window no
/// wider than `INLINE_WINDOW`), without a lookup per cycle column, on this thread since the last
/// reset. Test-support only.
#[cfg(any(test, feature = "test-support"))]
pub fn move_cols_fused_rows() -> usize {
    MOVE_COLS_FUSED_ROWS.with(std::cell::Cell::get)
}

/// Worker chunks a large column move's window ran on this thread since the last reset: a store
/// with at least `MOVE_COLS_PARALLEL_MIN` cells splits its touched bands across up to sixteen
/// workers. Test-support only.
#[cfg(any(test, feature = "test-support"))]
pub fn move_cols_parallel_chunks() -> usize {
    MOVE_COLS_PARALLEL_CHUNKS.with(std::cell::Cell::get)
}

/// Cells a column move put back into a row map through `extract_if`/`insert` (a sparse or blank
/// row) on this thread since the last reset. Test-support only.
#[cfg(any(test, feature = "test-support"))]
pub fn move_cols_reinserted_cells() -> usize {
    MOVE_COLS_REINSERTED_CELLS.with(std::cell::Cell::get)
}

/// Starts both column-move counters again from zero.
#[cfg(any(test, feature = "test-support"))]
pub fn reset_move_cols_counters() {
    MOVE_COLS_IN_PLACE_ROWS.with(|count| count.set(0));
    MOVE_COLS_FUSED_ROWS.with(|count| count.set(0));
    MOVE_COLS_PARALLEL_CHUNKS.with(|count| count.set(0));
    MOVE_COLS_REINSERTED_CELLS.with(|count| count.set(0));
}

#[cfg(any(test, feature = "test-support"))]
fn record_cell_update() {
    CELL_UPDATES.with(|count| count.set(count.get().saturating_add(1)));
}
#[cfg(not(any(test, feature = "test-support")))]
fn record_cell_update() {}

#[cfg(any(test, feature = "test-support"))]
fn record_parallel_chunks(n: usize) {
    PARALLEL_HINT_CHUNKS.with(|count| count.set(count.get().saturating_add(n)));
}
#[cfg(not(any(test, feature = "test-support")))]
fn record_parallel_chunks(_: usize) {}

/// Worker chunks a parallel hinted formula rewrite ran on this thread since the last reset: a
/// large rewrite splits its bands across workers, a small one stays on one. Test-support only.
#[cfg(any(test, feature = "test-support"))]
pub fn parallel_hint_chunks() -> usize {
    PARALLEL_HINT_CHUNKS.with(std::cell::Cell::get)
}

/// Starts [`parallel_hint_chunks`] again from zero.
#[cfg(any(test, feature = "test-support"))]
pub fn reset_parallel_hint_chunks() {
    PARALLEL_HINT_CHUNKS.with(|count| count.set(0));
}

#[cfg(any(test, feature = "test-support"))]
fn record_hinted_row_lookups(n: usize) {
    HINTED_ROW_LOOKUPS.with(|count| count.set(count.get().saturating_add(n)));
}
#[cfg(not(any(test, feature = "test-support")))]
fn record_hinted_row_lookups(_: usize) {}

/// Row-map lookups a parallel hinted formula rewrite made on this thread since the last reset:
/// a worker looks each row of its band up once and visits the hints of that row in place.
/// Test-support only.
#[cfg(any(test, feature = "test-support"))]
pub fn hinted_row_lookups() -> usize {
    HINTED_ROW_LOOKUPS.with(std::cell::Cell::get)
}

/// Starts [`hinted_row_lookups`] again from zero.
#[cfg(any(test, feature = "test-support"))]
pub fn reset_hinted_row_lookups() {
    HINTED_ROW_LOOKUPS.with(|count| count.set(0));
}

#[cfg(any(test, feature = "test-support"))]
fn record_hinted_row_walks(n: usize) {
    HINTED_ROW_WALKS.with(|count| count.set(count.get().saturating_add(n)));
}
#[cfg(not(any(test, feature = "test-support")))]
fn record_hinted_row_walks(_: usize) {}

/// Bands a parallel hinted formula rewrite walked its rows as one ordered range instead of a
/// row-map lookup per hinted row, on this thread since the last reset. Test-support only.
#[cfg(any(test, feature = "test-support"))]
pub fn hinted_row_walks() -> usize {
    HINTED_ROW_WALKS.with(std::cell::Cell::get)
}

/// Starts [`hinted_row_walks`] again from zero.
#[cfg(any(test, feature = "test-support"))]
pub fn reset_hinted_row_walks() {
    HINTED_ROW_WALKS.with(|count| count.set(0));
}

#[cfg(any(test, feature = "test-support"))]
fn record_hinted_queue_claims(n: usize) {
    HINTED_QUEUE_CLAIMS.with(|count| count.set(count.get().saturating_add(n)));
}
#[cfg(not(any(test, feature = "test-support")))]
fn record_hinted_queue_claims(_: usize) {}

/// Bands a parallel hinted formula rewrite claimed from its shared queue on this thread since the
/// last reset: workers take bands as they finish instead of owning a fixed chunk. Test-support
/// only.
#[cfg(any(test, feature = "test-support"))]
pub fn hinted_queue_claims() -> usize {
    HINTED_QUEUE_CLAIMS.with(std::cell::Cell::get)
}

/// Starts [`hinted_queue_claims`] again from zero.
#[cfg(any(test, feature = "test-support"))]
pub fn reset_hinted_queue_claims() {
    HINTED_QUEUE_CLAIMS.with(|count| count.set(0));
}

#[cfg(any(test, feature = "test-support"))]
fn record_hinted_rewrite(n: usize) {
    HINTED_REWRITE_CELLS.with(|count| count.set(count.get().saturating_add(n)));
}
#[cfg(not(any(test, feature = "test-support")))]
fn record_hinted_rewrite(_: usize) {}

/// Single-cell [`CellStore::update`] calls on this thread since the last reset: a batched hinted
/// formula rewrite leaves it at zero. Test-support only.
#[cfg(any(test, feature = "test-support"))]
pub fn cell_update_calls() -> usize {
    CELL_UPDATES.with(std::cell::Cell::get)
}

/// Starts [`cell_update_calls`] again from zero.
#[cfg(any(test, feature = "test-support"))]
pub fn reset_cell_update_calls() {
    CELL_UPDATES.with(|count| count.set(0));
}

/// Formulas replaced through the batched hinted walk ([`CellStore::rewrite_formulas_hinted`]) on
/// this thread since the last reset. Test-support only.
#[cfg(any(test, feature = "test-support"))]
pub fn hinted_rewrite_cells() -> usize {
    HINTED_REWRITE_CELLS.with(std::cell::Cell::get)
}

/// Starts [`hinted_rewrite_cells`] again from zero.
#[cfg(any(test, feature = "test-support"))]
pub fn reset_hinted_rewrite_cells() {
    HINTED_REWRITE_CELLS.with(|count| count.set(0));
}

#[cfg(any(test, feature = "test-support"))]
fn record_rows_taken(n: usize) {
    ROWS_TAKEN_CELLS.with(|count| count.set(count.get().saturating_add(n)));
}
#[cfg(not(any(test, feature = "test-support")))]
fn record_rows_taken(_: usize) {}

#[cfg(any(test, feature = "test-support"))]
fn record_rows_put(n: usize) {
    ROWS_PUT_CELLS.with(|count| count.set(count.get().saturating_add(n)));
}
#[cfg(not(any(test, feature = "test-support")))]
fn record_rows_put(_: usize) {}

/// Starts the taken/put cell counters again from zero.
#[cfg(any(test, feature = "test-support"))]
pub fn reset_rows_moved() {
    ROWS_TAKEN_CELLS.with(|count| count.set(0));
    ROWS_PUT_CELLS.with(|count| count.set(0));
}

/// Cells `take_rows` removed from the store on this thread since the last reset.
#[cfg(any(test, feature = "test-support"))]
pub fn rows_taken_cells() -> usize {
    ROWS_TAKEN_CELLS.with(std::cell::Cell::get)
}

/// Cells `put_rows` stored back on this thread since the last reset.
#[cfg(any(test, feature = "test-support"))]
pub fn rows_put_cells() -> usize {
    ROWS_PUT_CELLS.with(std::cell::Cell::get)
}

fn has_value(cell: &Cell) -> bool {
    cell.has_content()
}

/// [`CellStore::rewrite_formulas_hinted`] over one owned band: the hints are sorted, so each
/// row's column map is looked up once and each hinted cell once.
fn rewrite_band_hints(
    band: &mut Band,
    hints: &[CellRef],
    f: &mut impl FnMut(CellRef, &Formula) -> Option<Formula>,
    replaced: &mut usize,
    array_delta: &mut i64,
) {
    let mut h = 0;
    while h < hints.len() {
        let row_key = hints[h].row;
        let mut he = h + 1;
        while he < hints.len() && hints[he].row == row_key {
            he += 1;
        }
        if let Some(cols) = band.rows.get_mut(&row_key) {
            for &hint in &hints[h..he] {
                let Some(cell) = cols.get_mut(&hint.col) else { continue };
                let old_array = match cell.formula.as_ref() {
                    Some(formula) => formula.array.is_some(),
                    None => continue,
                };
                let next = cell.formula.as_ref().and_then(|formula| f(hint, formula));
                let Some(new) = next else { continue };
                let new_array = new.array.is_some();
                if old_array != new_array {
                    *array_delta += if new_array { 1 } else { -1 };
                }
                cell.formula = Some(Arc::new(new));
                *replaced += 1;
            }
        }
        h = he;
    }
}

/// What a [`CellStore::rewrite_formulas_hinted_parallel`] batch did: the hinted formulas read
/// (formula cells met, not counting the caller's already-counted probe), the changed formulas it
/// replaced and the array-anchor delta the store's derived count needs. Internal to the model.
#[derive(Debug, Default)]
pub(crate) struct ParallelHintedRewrite {
    pub(crate) read: usize,
    pub(crate) replaced: usize,
    pub(crate) adjusted: usize,
    row_lookups: usize,
    row_walks: usize,
    claims: usize,
    array_delta: i64,
}

/// One band a parallel hinted rewrite touches: its key, the range of its hints and the band taken
/// out of the store while the workers run.
type BandJob = (u32, std::ops::Range<usize>, Arc<Band>);

/// Runs the touched bands of a parallel hinted rewrite (up to sixteen workers, never on wasm):
/// the workers claim bands one at a time from a shared queue, so a worker the host delays does
/// not hold a fixed chunk's bands while the others idle. A single worker runs the jobs on this
/// thread. Each worker owns the band it claims; the stats are summed in join order.
fn rewrite_jobs(
    jobs: &mut [BandJob],
    hints: &[CellRef],
    probe: Option<CellRef>,
    f: &(impl Fn(CellRef, &Formula) -> Option<Formula> + Sync),
) -> ParallelHintedRewrite {
    #[cfg(target_arch = "wasm32")]
    let workers = 1usize;
    #[cfg(not(target_arch = "wasm32"))]
    let workers = std::thread::available_parallelism().map(std::num::NonZero::get).unwrap_or(1).min(16).min(jobs.len());
    if workers <= 1 {
        let mut stats = ParallelHintedRewrite::default();
        for (_, range, band) in jobs.iter_mut() {
            stats.claims += 1;
            rewrite_band_parallel(band, &hints[range.clone()], probe, f, &mut stats);
        }
        return stats;
    }
    record_parallel_chunks(workers);
    let queue: Vec<std::sync::Mutex<&mut BandJob>> = jobs.iter_mut().map(std::sync::Mutex::new).collect();
    let next = std::sync::atomic::AtomicUsize::new(0);
    let queue = &queue;
    let next = &next;
    std::thread::scope(|scope| {
        let handles: Vec<_> = (0..workers)
            .map(|_| {
                scope.spawn(move || {
                    let mut stats = ParallelHintedRewrite::default();
                    loop {
                        let i = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        let Some(slot) = queue.get(i) else { break };
                        let mut job = slot.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                        let (_, range, band) = &mut **job;
                        rewrite_band_parallel(band, &hints[range.clone()], probe, f, &mut stats);
                        stats.claims += 1;
                    }
                    stats
                })
            })
            .collect();
        let mut stats = ParallelHintedRewrite::default();
        for handle in handles {
            let part = handle.join().unwrap_or_default();
            stats.read += part.read;
            stats.replaced += part.replaced;
            stats.adjusted += part.adjusted;
            stats.row_lookups += part.row_lookups;
            stats.row_walks += part.row_walks;
            stats.claims += part.claims;
            stats.array_delta += part.array_delta;
        }
        stats
    })
}

/// One worker's share of a parallel hinted rewrite: probe the band without copying it, collect
/// the changed formulas, then copy the band once and store them; a band with no change stays
/// shared. The caller's probe cell is neither read nor adjusted here (it was counted before).
fn rewrite_band_parallel(
    slot: &mut Arc<Band>,
    hints: &[CellRef],
    probe: Option<CellRef>,
    f: &(impl Fn(CellRef, &Formula) -> Option<Formula> + Sync),
    stats: &mut ParallelHintedRewrite,
) {
    // An unshared band (the common case after a cell move that already copied it) is rewritten
    // in place; only a band still shared with a snapshot probes first and copies on a change.
    if Arc::strong_count(slot) == 1
        && let Some(band) = Arc::get_mut(slot)
    {
        // The hints are sorted, so the band's rows are walked once in order, taking each row's
        // hints together instead of looking a row up for every hint or for every hinted row:
        // one range walk over the band covers its hinted rows, and each hint looks up its cell.
        if let Some(first) = hints.first() {
            stats.row_walks += 1;
            let last_row = hints[hints.len() - 1].row;
            let mut h = 0;
            for (row, cols) in band.rows.range_mut(first.row..=last_row) {
                while h < hints.len() && hints[h].row < *row {
                    h += 1;
                }
                if h >= hints.len() || hints[h].row != *row {
                    continue;
                }
                let start = h;
                while h < hints.len() && hints[h].row == *row {
                    h += 1;
                }
                stats.row_lookups += 1;
                for &hint in &hints[start..h] {
                    let Some(cell) = cols.get_mut(&hint.col) else { continue };
                    let Some(old) = cell.formula.as_ref() else { continue };
                    let old_array = old.array.is_some();
                    let is_probe = probe == Some(hint);
                    if !is_probe {
                        stats.read += 1;
                    }
                    let next = f(hint, old);
                    if let Some(new) = next {
                        if !is_probe {
                            stats.adjusted += 1;
                        }
                        if old_array != new.array.is_some() {
                            stats.array_delta += if new.array.is_some() { 1 } else { -1 };
                        }
                        cell.formula = Some(Arc::new(new));
                        stats.replaced += 1;
                    }
                }
            }
        }
        return;
    }
    let mut changes: Vec<(CellRef, Formula)> = Vec::new();
    {
        let band: &Band = slot;
        let mut h = 0;
        while h < hints.len() {
            let row = hints[h].row;
            let mut he = h + 1;
            while he < hints.len() && hints[he].row == row {
                he += 1;
            }
            stats.row_lookups += 1;
            if let Some(cols) = band.rows.get(&row) {
                for &hint in &hints[h..he] {
                    let Some(cell) = cols.get(&hint.col) else { continue };
                    let Some(formula) = cell.formula.as_ref() else { continue };
                    let is_probe = probe == Some(hint);
                    if !is_probe {
                        stats.read += 1;
                    }
                    if let Some(new) = f(hint, formula) {
                        if !is_probe {
                            stats.adjusted += 1;
                        }
                        changes.push((hint, new));
                    }
                }
            }
            h = he;
        }
    }
    if changes.is_empty() {
        return;
    }
    let band = Arc::make_mut(slot);
    let mut pending = changes.into_iter().peekable();
    while let Some((first, first_new)) = pending.next() {
        let row = first.row;
        stats.row_lookups += 1;
        let cols = band.rows.get_mut(&row);
        let mut store = |hint: CellRef, new: Formula, cols: &mut BTreeMap<u32, Cell>| {
            let Some(cell) = cols.get_mut(&hint.col) else { return };
            let Some(old) = cell.formula.as_ref() else { return };
            if old.array.is_some() != new.array.is_some() {
                stats.array_delta += if new.array.is_some() { 1 } else { -1 };
            }
            cell.formula = Some(Arc::new(new));
            stats.replaced += 1;
        };
        if let Some(cols) = cols {
            store(first, first_new, cols);
            while pending.peek().is_some_and(|(c, _)| c.row == row) {
                if let Some((hint, new)) = pending.next() {
                    store(hint, new, cols);
                }
            }
        } else {
            while pending.peek().is_some_and(|(c, _)| c.row == row) {
                pending.next();
            }
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
struct Band {
    /// row → (col → cell)
    rows: BTreeMap<u32, BTreeMap<u32, Cell>>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct CellStore {
    bands: BTreeMap<u32, Arc<Band>>,
    len: usize,
    /// Cells holding Python code; `None` once an in-place edit could have changed one.
    #[serde(skip)]
    python: Option<usize>,
    /// Formulas that are legacy array anchors; `None` like [`CellStore::python`].
    #[serde(skip)]
    arrays: Option<usize>,
}

/// Counts are derived state: a store compares by what it holds, not by whether it knows the counts.
impl PartialEq for CellStore {
    fn eq(&self, other: &Self) -> bool {
        self.len == other.len && self.bands == other.bands
    }
}

/// What a store's derived counts remember of one cell.
type Counts = (bool, bool);

fn cell_counts(cell: &Cell) -> Counts {
    (cell.py.is_some(), cell.formula.as_ref().is_some_and(|formula| formula.array.is_some()))
}

/// What one column move's window did, summed across workers before the store records it: dense
/// rows rotated through the fused range walk, dense rows rotated with per-column lookups (a wide
/// window), cells reinserted (sparse or blank rows) and blanks dropped.
#[derive(Debug, Default)]
struct MoveColsStats {
    fused: usize,
    in_place: usize,
    reinserted: usize,
    blanks: usize,
}

/// Permutes one touched band's rows in place: a dense row rotates its window values among the
/// entries already in its row map (through one mutable walk when the window fits `INLINE_WINDOW`,
/// else by looking each cycle column up), a sparse or blank row extracts its window and stores
/// each cell at its moved column. Pairs are appended row-major and stats accumulated.
#[allow(clippy::too_many_arguments)]
fn move_band_cols(
    band: &mut Band,
    from: u32,
    count: u32,
    to: u32,
    c0: u32,
    c1: u32,
    width: usize,
    cycles: &[Vec<usize>],
    moved: &[(u32, u32)],
    pairs: &mut Vec<(CellRef, CellRef)>,
    stats: &mut MoveColsStats,
) {
    let end = from.saturating_add(count);
    let mut scratch: Vec<(u32, Cell)> = Vec::new();
    for (row, cols) in band.rows.iter_mut() {
        let mut dense = false;
        if width <= INLINE_WINDOW {
            // One mutable walk over the window both checks the row and gathers its cells: a dense
            // row rotates the gathered references among themselves, so the row tree is walked
            // once and no cycle column is looked up again.
            let mut empty = false;
            {
                let mut slots: [Option<&mut Cell>; INLINE_WINDOW] = std::array::from_fn(|_| None);
                let mut cells = 0usize;
                let mut nonblank = true;
                for (col, cell) in cols.range_mut(c0..=c1) {
                    cells += 1;
                    if cell.is_blank() {
                        nonblank = false;
                        break;
                    }
                    slots[(col - c0) as usize] = Some(cell);
                }
                if cells == 0 {
                    empty = true;
                } else if nonblank && cells == width {
                    for cycle in cycles {
                        let first = cycle[0];
                        let Some(slot) = slots[first].as_deref_mut() else { continue };
                        let mut holding = std::mem::take(slot);
                        for &next in &cycle[1..] {
                            if let Some(slot) = slots[next].as_deref_mut() {
                                holding = std::mem::replace(slot, holding);
                            }
                        }
                        if let Some(slot) = slots[first].as_deref_mut() {
                            *slot = holding;
                        }
                    }
                    stats.fused += 1;
                    dense = true;
                }
            }
            if empty {
                continue;
            }
        } else {
            let mut cells = 0usize;
            let mut nonblank = true;
            for (_, cell) in cols.range(c0..=c1) {
                cells += 1;
                if cell.is_blank() {
                    nonblank = false;
                    break;
                }
            }
            if cells == 0 {
                continue;
            }
            if nonblank && cells == width {
                for cycle in cycles {
                    let first = c0 + cycle[0] as u32;
                    let Some(slot) = cols.get_mut(&first) else { continue };
                    let mut holding = std::mem::take(slot);
                    for &next in &cycle[1..] {
                        if let Some(slot) = cols.get_mut(&(c0 + next as u32)) {
                            holding = std::mem::replace(slot, holding);
                        }
                    }
                    if let Some(slot) = cols.get_mut(&first) {
                        *slot = holding;
                    }
                }
                dense = true;
            }
        }
        if dense {
            for &(col, to_col) in moved {
                pairs.push((CellRef::new(*row, col), CellRef::new(*row, to_col)));
            }
            stats.in_place += 1;
            continue;
        }
        if cols.range(c0..=c1).next().is_none() {
            continue;
        }
        scratch.extend(cols.extract_if(c0..=c1, |_, _| true));
        for (col, cell) in scratch.drain(..) {
            let to_col = block_col(col, from, end, count, to);
            if to_col != col {
                pairs.push((CellRef::new(*row, col), CellRef::new(*row, to_col)));
            }
            // As `put_rows` did: a blank cell clears its destination instead of landing.
            if cell.is_blank() {
                stats.blanks += 1;
                continue;
            }
            cols.insert(to_col, cell);
            stats.reinserted += 1;
        }
    }
}

/// Runs one processor per chunk of touched bands (up to sixteen workers, never on wasm) and
/// returns the pairs in band order with the summed stats; a small store or a single chunk stays
/// on this thread.
#[allow(clippy::too_many_arguments)]
fn move_cols_jobs(
    jobs: &mut [(u32, Arc<Band>)],
    from: u32,
    count: u32,
    to: u32,
    c0: u32,
    c1: u32,
    width: usize,
    cycles: &[Vec<usize>],
    moved: &[(u32, u32)],
    store_len: usize,
    parallel: bool,
) -> (Vec<(CellRef, CellRef)>, MoveColsStats) {
    #[cfg(target_arch = "wasm32")]
    let workers = {
        let _ = parallel;
        1usize
    };
    #[cfg(not(target_arch = "wasm32"))]
    let workers = if parallel { std::thread::available_parallelism().map(std::num::NonZero::get).unwrap_or(1).min(16).min(jobs.len()) } else { 1 };
    if workers <= 1 {
        let mut pairs = Vec::with_capacity(store_len);
        let mut stats = MoveColsStats::default();
        for (_, band) in jobs.iter_mut() {
            let band = Arc::make_mut(band);
            move_band_cols(band, from, count, to, c0, c1, width, cycles, moved, &mut pairs, &mut stats);
        }
        return (pairs, stats);
    }
    record_move_cols_chunks(workers);
    let chunk_size = jobs.len().div_ceil(workers);
    let cap = store_len.div_ceil(workers).saturating_add(64);
    let chunks: Vec<&mut [(u32, Arc<Band>)]> = jobs.chunks_mut(chunk_size).collect();
    std::thread::scope(|scope| {
        let handles: Vec<_> = chunks
            .into_iter()
            .map(|chunk| {
                scope.spawn(move || {
                    let mut pairs = Vec::with_capacity(cap);
                    let mut stats = MoveColsStats::default();
                    for (_, band) in chunk.iter_mut() {
                        let band = Arc::make_mut(band);
                        move_band_cols(band, from, count, to, c0, c1, width, cycles, moved, &mut pairs, &mut stats);
                    }
                    (pairs, stats)
                })
            })
            .collect();
        let mut pairs = Vec::new();
        let mut stats = MoveColsStats::default();
        for handle in handles {
            let (part, part_stats) = handle.join().unwrap_or_default();
            pairs.extend(part);
            stats.fused += part_stats.fused;
            stats.in_place += part_stats.in_place;
            stats.reinserted += part_stats.reinserted;
            stats.blanks += part_stats.blanks;
        }
        (pairs, stats)
    })
}

impl CellStore {
    pub fn new() -> Self {
        Self { python: Some(0), arrays: Some(0), ..Self::default() }
    }
    pub fn len(&self) -> usize {
        self.len
    }
    /// Cells holding Python code, when the store knows; `None` after an in-place edit that may
    /// have added or removed one (a reader then counts once and keeps the answer).
    pub fn python_cells(&self) -> Option<usize> {
        self.python
    }
    /// Legacy array formulas, when the store knows; see [`CellStore::python_cells`].
    pub fn array_formulas(&self) -> Option<usize> {
        self.arrays
    }
    /// Counts both derived numbers, reusing the cached ones, and remembers them.
    fn recount(&mut self) -> (usize, usize) {
        let mut counts = (0, 0);
        for (_, cell) in self.iter() {
            let (py, array) = cell_counts(cell);
            counts.0 += usize::from(py);
            counts.1 += usize::from(array);
        }
        self.python = Some(counts.0);
        self.arrays = Some(counts.1);
        counts
    }
    /// Cells holding Python code, counting once when an in-place edit left the count unknown.
    pub fn count_python_cells(&mut self) -> usize {
        match self.python {
            Some(n) => n,
            None => self.recount().0,
        }
    }
    /// Legacy array formulas, counting once when needed; see [`CellStore::count_python_cells`].
    pub fn count_array_formulas(&mut self) -> usize {
        match self.arrays {
            Some(n) => n,
            None => self.recount().1,
        }
    }
    /// Moves the cached counts by one cell: `remove` takes its counts out, `add` puts them in.
    fn shift_counts(&mut self, counts: Option<Counts>, add: bool) {
        let Some((py, array)) = counts else { return };
        let step = |known: Option<usize>| known.map(|n| if add { n + 1 } else { n.saturating_sub(1) });
        if py {
            self.python = step(self.python);
        }
        if array {
            self.arrays = step(self.arrays);
        }
    }
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
    pub fn get(&self, c: CellRef) -> Option<&Cell> {
        self.bands.get(&(c.row / BAND))?.rows.get(&c.row)?.get(&c.col)
    }
    /// Mutable access (copies the band if shared). The caller may change what a cell holds, so the
    /// derived counts are no longer known.
    pub fn get_mut(&mut self, c: CellRef) -> Option<&mut Cell> {
        self.python = None;
        self.arrays = None;
        self.value_mut(c)
    }
    /// Mutable access for a writer that only changes a stored cell's cached value: the cell's kind
    /// (formula, its array flag, Python code) is untouched, so the derived counts stay known. A
    /// caller that may change those takes [`CellStore::get_mut`].
    pub fn value_mut(&mut self, c: CellRef) -> Option<&mut Cell> {
        self.cell_mut(c)
    }
    /// Changes one stored cell through `f`, keeping the derived counts exact by comparing what the
    /// cell was and what `f` left: a rewrite that keeps the formula, its array flag or the Python
    /// code in place does not throw the counts away. `false` when the cell is not stored.
    pub fn update(&mut self, c: CellRef, f: impl FnOnce(&mut Cell)) -> bool {
        record_cell_update();
        let Some(cell) = self.cell_mut(c) else { return false };
        let old = cell_counts(cell);
        f(cell);
        let new = cell_counts(cell);
        self.shift_counts(Some(old), false);
        self.shift_counts(Some(new), true);
        true
    }
    /// [`CellStore::update`] for the hinted formulas of a reference rewrite: `hints` is sorted
    /// by cell, holds no duplicates and names the cells whose formula the edits can change; `f`
    /// gets each stored formula and answers its replacement, or `None` to keep it. The store is
    /// walked once over its bands and rows instead of looking each cell up on its own, a band is
    /// copied only when a hinted formula in it changes, and the cell's value, style and Python
    /// code stay untouched. The formula stays present, so the remembered counts move only when a
    /// replacement changes the array flag. Returns how many formulas were replaced.
    pub fn rewrite_formulas_hinted(&mut self, hints: &[CellRef], mut f: impl FnMut(CellRef, &Formula) -> Option<Formula>) -> usize {
        debug_assert!(hints.windows(2).all(|w| w[0] < w[1]), "its hints are sorted and unique");
        let mut replaced = 0usize;
        let mut array_delta: i64 = 0;
        let mut i = 0;
        while i < hints.len() {
            let band_key = hints[i].row / BAND;
            let mut j = i + 1;
            while j < hints.len() && hints[j].row / BAND == band_key {
                j += 1;
            }
            let Some(slot) = self.bands.get_mut(&band_key) else {
                i = j;
                continue;
            };
            if Arc::strong_count(slot) == 1 {
                if let Some(band) = Arc::get_mut(slot) {
                    rewrite_band_hints(band, &hints[i..j], &mut f, &mut replaced, &mut array_delta);
                }
            } else {
                // Probe the shared band without copying it; only the first change copies it.
                let mut found = None;
                {
                    let band: &Band = slot;
                    for (k, &hint) in hints[i..j].iter().enumerate() {
                        let Some(cell) = band.rows.get(&hint.row).and_then(|cols| cols.get(&hint.col)) else { continue };
                        let Some(formula) = cell.formula.as_ref() else { continue };
                        if let Some(new) = f(hint, formula) {
                            found = Some((k, hint, new));
                            break;
                        }
                    }
                }
                if let Some((k, hint, new)) = found {
                    let band = Arc::make_mut(slot);
                    if let Some(cell) = band.rows.get_mut(&hint.row).and_then(|cols| cols.get_mut(&hint.col)) {
                        let old_array = cell.formula.as_ref().is_some_and(|formula| formula.array.is_some());
                        let new_array = new.array.is_some();
                        if old_array != new_array {
                            array_delta += if new_array { 1 } else { -1 };
                        }
                        cell.formula = Some(Arc::new(new));
                        replaced += 1;
                    }
                    rewrite_band_hints(band, &hints[i + k + 1..j], &mut f, &mut replaced, &mut array_delta);
                }
            }
            i = j;
        }
        if array_delta != 0
            && let Some(n) = self.arrays
        {
            self.arrays = Some((n as i64 + array_delta).max(0) as usize);
        }
        if replaced > 0 {
            record_hinted_rewrite(replaced);
        }
        replaced
    }
    /// [`CellStore::rewrite_formulas_hinted`] for a large hinted rewrite: the hints are grouped by
    /// band and the bands are split across worker chunks (`std::thread::scope`, never on wasm),
    /// each worker probing and rewriting its own bands in parallel. The caller's `f` must be
    /// pure (results do not depend on the thread) and `Sync`; `probe` names the one hinted cell
    /// the caller already probed and counted (its work is not counted again here). A band stays
    /// shared with a snapshot unless one of its hinted formulas changes. Returns how many hinted
    /// formulas were read and how many were replaced.
    pub(crate) fn rewrite_formulas_hinted_parallel(
        &mut self,
        hints: &[CellRef],
        probe: Option<CellRef>,
        f: &(impl Fn(CellRef, &Formula) -> Option<Formula> + Sync),
    ) -> ParallelHintedRewrite {
        debug_assert!(hints.windows(2).all(|w| w[0] < w[1]), "its hints are sorted and unique");
        let mut ranges: Vec<(u32, std::ops::Range<usize>)> = Vec::new();
        let mut i = 0;
        while i < hints.len() {
            let band_key = hints[i].row / BAND;
            let mut j = i + 1;
            while j < hints.len() && hints[j].row / BAND == band_key {
                j += 1;
            }
            ranges.push((band_key, i..j));
            i = j;
        }
        // Take the touched bands out of the map so workers own disjoint bands; untouched bands
        // stay in the map, shared with any snapshot.
        let mut jobs: Vec<(u32, std::ops::Range<usize>, Arc<Band>)> =
            ranges.into_iter().filter_map(|(key, range)| Some((key, range, self.bands.remove(&key)?))).collect();
        if jobs.is_empty() {
            return ParallelHintedRewrite::default();
        }
        let stats = rewrite_jobs(&mut jobs, hints, probe, f);
        record_hinted_row_lookups(stats.row_lookups);
        record_hinted_row_walks(stats.row_walks);
        record_hinted_queue_claims(stats.claims);
        for (key, _range, band) in jobs {
            self.bands.insert(key, band);
        }
        if stats.array_delta != 0
            && let Some(n) = self.arrays
        {
            self.arrays = Some((n as i64 + stats.array_delta).max(0) as usize);
        }
        if stats.replaced > 0 {
            record_hinted_rewrite(stats.replaced);
        }
        stats
    }
    /// The stored cell's mutable slot, copying the band when it is shared.
    fn cell_mut(&mut self, c: CellRef) -> Option<&mut Cell> {
        let band = self.bands.get_mut(&(c.row / BAND))?;
        // An unshared band (the common case once an edit has touched it) is looked up once; a
        // shared one is checked first so a missing cell does not copy it.
        if Arc::strong_count(band) == 1 {
            let unique = Arc::get_mut(band)?;
            unique.rows.get_mut(&c.row)?.get_mut(&c.col)
        } else {
            if !band.rows.get(&c.row).is_some_and(|r| r.contains_key(&c.col)) {
                return None;
            }
            let unique = Arc::make_mut(band);
            unique.rows.get_mut(&c.row)?.get_mut(&c.col)
        }
    }
    /// Stores a cell; a default (empty, unstyled) cell is removed instead.
    pub fn set(&mut self, c: CellRef, cell: Cell) {
        if cell.is_blank() {
            self.remove(c);
            return;
        }
        let counts = cell_counts(&cell);
        let band = Arc::make_mut(self.bands.entry(c.row / BAND).or_default());
        let old = band.rows.entry(c.row).or_default().insert(c.col, cell);
        if old.is_none() {
            self.len += 1;
        }
        self.shift_counts(old.as_ref().map(cell_counts), false);
        self.shift_counts(Some(counts), true);
    }
    /// Puts every cell in the band its row says and recounts the length — serialized band keys
    /// and the cached count are derived state, and the ones a file carries are not trusted. Cells
    /// outside the sheet grid are dropped; returns how many (#1008).
    pub fn rebuild(&mut self) -> usize {
        let mut out = CellStore::new();
        let mut dropped = 0;
        for (_, band) in std::mem::take(&mut self.bands) {
            for (row, cols) in band.rows.iter() {
                for (col, cell) in cols.iter() {
                    let at = CellRef::new(*row, *col);
                    if at.is_valid() {
                        out.set(at, cell.clone());
                    } else {
                        dropped += 1;
                    }
                }
            }
        }
        *self = out;
        dropped
    }

    pub fn remove(&mut self, c: CellRef) -> Option<Cell> {
        let key = c.row / BAND;
        let band = self.bands.get_mut(&key)?;
        if !band.rows.get(&c.row).is_some_and(|r| r.contains_key(&c.col)) {
            return None;
        }
        let b = Arc::make_mut(band);
        let row = b.rows.get_mut(&c.row)?;
        let old = row.remove(&c.col);
        if row.is_empty() {
            b.rows.remove(&c.row);
        }
        if b.rows.is_empty() {
            self.bands.remove(&key);
        }
        if old.is_some() {
            self.len -= 1;
        }
        self.shift_counts(old.as_ref().map(cell_counts), false);
        old
    }
    /// Cells in `r`, row-major. Efficient for sparse data: skips empty bands and rows.
    pub fn iter_range(&self, r: RangeRef) -> impl Iterator<Item = (CellRef, &Cell)> + '_ {
        let (b0, b1) = (r.start.row / BAND, r.end.row / BAND);
        self.bands.range(b0..=b1).flat_map(move |(_, band)| {
            band.rows
                .range(r.start.row..=r.end.row)
                .flat_map(move |(row, cols)| cols.range(r.start.col..=r.end.col).map(move |(col, cell)| (CellRef::new(*row, *col), cell)))
        })
    }
    pub fn iter(&self) -> impl Iterator<Item = (CellRef, &Cell)> + '_ {
        self.bands
            .values()
            .flat_map(|band| band.rows.iter().flat_map(|(row, cols)| cols.iter().map(move |(col, cell)| (CellRef::new(*row, *col), cell))))
    }
    /// Cells of one row in `c0..=c1`.
    pub fn row(&self, row: u32, c0: u32, c1: u32) -> impl Iterator<Item = (u32, &Cell)> + '_ {
        self.bands.get(&(row / BAND)).and_then(|b| b.rows.get(&row)).into_iter().flat_map(move |cols| cols.range(c0..=c1).map(|(c, cell)| (*c, cell)))
    }
    /// Smallest range containing every stored cell, `None` when empty.
    pub fn used_range(&self) -> Option<RangeRef> {
        let first_band = self.bands.values().next()?;
        let last_band = self.bands.values().next_back()?;
        let r0 = *first_band.rows.keys().next()?;
        let r1 = *last_band.rows.keys().next_back()?;
        let mut c0 = u32::MAX;
        let mut c1 = 0;
        for band in self.bands.values() {
            for cols in band.rows.values() {
                if let (Some(a), Some(b)) = (cols.keys().next(), cols.keys().next_back()) {
                    c0 = c0.min(*a);
                    c1 = c1.max(*b);
                }
            }
        }
        if c0 == u32::MAX {
            return None;
        }
        Some(RangeRef::new(CellRef::new(r0, c0), CellRef::new(r1, c1)))
    }
    /// Last stored row in column `col` at or above `below_or_at` (for Ctrl+arrow navigation).
    pub fn has(&self, c: CellRef) -> bool {
        self.get(c).is_some_and(has_value)
    }
    /// Last row (inclusive, capped at `cap`) of the maximal run of contiguous rows at or after
    /// `from.row` that store a cell in `from.col` with a non-empty *value* in `from.col`. `None`
    /// when `from` itself doesn't qualify.
    ///
    /// Deliberately narrower than `has`/`get` (which also count a formula with no cached value
    /// yet, for Ctrl+arrow navigation): this matches `Sheet::value_ref`, whose callers test the
    /// `Value` it returns with `!v.is_empty()` regardless of whether a formula produced it — a
    /// formula cell with an empty cached value (`=""`, or not yet recalculated) is "empty" to
    /// them. A stored cell with no value and no formula (for example a formatted spill child) does
    /// fall through to `spill` in `value_ref`, so `last_contiguous_nonempty` asks `value_ref`
    /// about the row where this run stops.
    ///
    /// Walks each band's row map with `BTreeMap::range` (one in-order pass per band) instead of
    /// one `get` per row, so a long, densely-populated run costs roughly one tree-traversal step
    /// per row rather than one binary search per row.
    pub fn contiguous_value_run(&self, from: CellRef, cap: u32) -> Option<u32> {
        let mut last = None;
        let mut expect = from.row;
        while expect <= cap {
            let band_key = expect / BAND;
            let Some(band) = self.bands.get(&band_key) else { break };
            let band_hi = ((band_key + 1) * BAND - 1).min(cap);
            let mut advanced = false;
            for (r, cols) in band.rows.range(expect..=band_hi) {
                if *r != expect || cols.get(&from.col).is_none_or(|c| c.value.is_empty()) {
                    return last;
                }
                last = Some(expect);
                expect += 1;
                advanced = true;
            }
            if !advanced {
                break;
            }
        }
        last
    }
    /// Positions whose cells differ between `self` and `other` (stored on one side only, or not
    /// equal). Bands both stores share are skipped, so comparing an edited copy with the store
    /// it was cloned from only visits the bands the edit touched.
    pub fn diff(&self, other: &CellStore) -> Vec<CellRef> {
        let empty = Band::default();
        let mut keys: Vec<u32> = self.bands.keys().chain(other.bands.keys()).copied().collect();
        keys.sort_unstable();
        keys.dedup();
        let mut out = Vec::new();
        for k in keys {
            let (a, b) = (self.bands.get(&k), other.bands.get(&k));
            if let (Some(a), Some(b)) = (a, b)
                && Arc::ptr_eq(a, b)
            {
                continue;
            }
            let (a, b) = (a.map_or(&empty, |x| x), b.map_or(&empty, |x| x));
            for (row, cols) in &a.rows {
                for (col, cell) in cols {
                    if b.rows.get(row).and_then(|r| r.get(col)) != Some(cell) {
                        out.push(CellRef::new(*row, *col));
                    }
                }
            }
            for (row, cols) in &b.rows {
                for col in cols.keys() {
                    if !a.rows.get(row).is_some_and(|r| r.contains_key(col)) {
                        out.push(CellRef::new(*row, *col));
                    }
                }
            }
        }
        out
    }
    /// Approximate heap storage kept alive by this snapshot's bands that `newer` no longer
    /// shares. This is for bounding Undo history, not for reporting process memory: BTreeMap
    /// nodes and allocator overhead vary by platform. Shared formulas and values are counted
    /// only when the newer band no longer holds the same Arc.
    pub fn retained_bytes_against(&self, newer: &CellStore) -> usize {
        use std::mem::size_of;

        let mut bytes = 0usize;
        for (key, band) in &self.bands {
            let next = newer.bands.get(key);
            if next.is_some_and(|b| Arc::ptr_eq(b, band)) {
                continue;
            }
            bytes = bytes.saturating_add(size_of::<Band>());
            for (row, cols) in &band.rows {
                bytes = bytes.saturating_add(size_of::<u32>() + 3 * size_of::<usize>());
                let next_row = next.and_then(|b| b.rows.get(row));
                for (col, cell) in cols {
                    // Cells and BTreeMap nodes are duplicated with a cloned band even when
                    // their formula/value Arcs are still shared with the next snapshot.
                    bytes = bytes.saturating_add(size_of::<u32>() + size_of::<Cell>() + 3 * size_of::<usize>());
                    let next_cell = next_row.and_then(|r| r.get(col));
                    if let Some(formula) = &cell.formula
                        && !next_cell.and_then(|c| c.formula.as_ref()).is_some_and(|f| Arc::ptr_eq(f, formula))
                    {
                        bytes = bytes.saturating_add(size_of::<crate::cell::Formula>() + formula.text.len());
                        if let Some(expr) = &formula.expr {
                            expr.walk(&mut |_| bytes = bytes.saturating_add(size_of::<gridcraft_formula::Expr>()));
                        }
                    }
                    match &cell.value {
                        gridcraft_core::Value::Text(text)
                            if !next_cell.and_then(|c| c.value.as_text()).is_some_and(|t| std::ptr::eq(t, text.as_ref())) =>
                        {
                            bytes = bytes.saturating_add(text.len());
                        }
                        gridcraft_core::Value::Array(array)
                            if !next_cell.is_some_and(|c| matches!(&c.value, gridcraft_core::Value::Array(a) if Arc::ptr_eq(a, array))) =>
                        {
                            bytes = bytes.saturating_add(
                                size_of::<gridcraft_core::Array>() + array.data.len().saturating_mul(size_of::<gridcraft_core::Value>()),
                            );
                        }
                        _ => {}
                    }
                }
            }
        }
        bytes
    }
    /// Removes every cell in `r` and returns them, row-major.
    pub fn take_range(&mut self, r: RangeRef) -> Vec<(CellRef, Cell)> {
        if r.end.col < gridcraft_core::MAX_COLS - 1 {
            // A block with columns to its right: cutting it out of each row map measured slower
            // than removing its cells one by one (#3575).
            let keys: Vec<CellRef> = self.iter_range(r).map(|(c, _)| c).collect();
            return keys.into_iter().filter_map(|c| self.remove(c).map(|cell| (c, cell))).collect();
        }
        let rows = self.take_rows(r.start.row..=r.end.row, r.start.col..=r.end.col);
        rows.into_iter().flat_map(|(row, cols)| cols.into_iter().map(move |(col, cell)| (CellRef::new(row, col), cell))).collect()
    }
    /// Rows strictly greater than or equal to `from` moved by `delta` (positive = down). Rows that
    /// would land before `from`... callers delete the vacated block first.
    pub fn shift_rows(&mut self, from: u32, delta: i64) {
        let moved = self.take_rows(from..=u32::MAX, 0..=u32::MAX);
        self.put_rows(moved.into_iter().filter_map(|(row, cols)| Some((shifted(row, delta, gridcraft_core::MAX_ROWS)?, cols))));
    }
    pub fn shift_cols(&mut self, from: u32, delta: i64) {
        let moved = self.take_rows(0..=u32::MAX, from..=u32::MAX);
        self.put_rows(moved.into_iter().map(|(row, cols)| (row, shift_keys(cols, delta))));
    }
    /// Lays the `count` columns standing at `from` down at `to` and moves the columns they
    /// displace the other way, in one pass over the window: the permutation a column move makes
    /// of the sheet, where the command's three steps (make room, move the block, close the hole)
    /// take the cells out and put them back three times. Every cell whose column changes is
    /// returned as `(from, to)`, row-major. A cell whose column does not change stays where it
    /// is, blank or not: the three steps re-stored every cell right of the window, which dropped
    /// the blank ones there.
    pub fn move_cols(&mut self, from: u32, count: u32, to: u32) -> Vec<(CellRef, CellRef)> {
        let end = from.saturating_add(count);
        let far = from.max(to).saturating_add(count);
        if count == 0 || from == to || far > gridcraft_core::MAX_COLS {
            return Vec::new();
        }
        // The window the permutation touches: the block and the columns it displaces. Every cell
        // in it keeps its row and band, so each touched row's column map is permuted in place:
        // the cells never leave the store (`len` and the derived counts do not move) and a band
        // with nothing in the window stays shared with a snapshot.
        let (c0, c1) = (from.min(to), far - 1);
        let width = (c1 - c0 + 1) as usize;
        // The window's permutation as cycles over its columns (relative to the window's start),
        // once for every dense row: a row that holds every window column (and no blank) can rotate
        // its values among the entries already in its row map.
        let mut cycles: Vec<Vec<usize>> = Vec::new();
        let mut seen = vec![false; width];
        for start in 0..width {
            if seen[start] {
                continue;
            }
            let mut cycle = Vec::new();
            let mut col = start;
            loop {
                seen[col] = true;
                cycle.push(col);
                col = (block_col(c0 + col as u32, from, end, count, to) - c0) as usize;
                if col == start {
                    break;
                }
            }
            cycles.push(cycle);
        }
        let moved: Vec<(u32, u32)> = (c0..=c1)
            .filter_map(|col| {
                let to_col = block_col(col, from, end, count, to);
                (to_col != col).then_some((col, to_col))
            })
            .collect();
        // A band still shared with a snapshot is probed before the copy, so a band with no cell
        // in the window stays shared; the touched bands leave the map and come back with their
        // permuted rows (a large store splits them across workers).
        let touched: Vec<u32> = self
            .bands
            .iter()
            .filter_map(|(key, slot)| {
                (Arc::strong_count(slot) == 1 || slot.rows.values().any(|cols| cols.range(c0..=c1).next().is_some())).then_some(*key)
            })
            .collect();
        let mut jobs: Vec<(u32, Arc<Band>)> = Vec::with_capacity(touched.len());
        for key in touched {
            if let Some(band) = self.bands.remove(&key) {
                jobs.push((key, band));
            }
        }
        let parallel = self.len >= MOVE_COLS_PARALLEL_MIN && jobs.len() > 1;
        let (pairs, stats) = move_cols_jobs(&mut jobs, from, count, to, c0, c1, width, &cycles, &moved, self.len, parallel);
        for (key, band) in jobs {
            self.bands.insert(key, band);
        }
        self.len = self.len.saturating_sub(stats.blanks);
        record_move_cols_fused(stats.fused);
        record_move_cols_in_place(stats.in_place);
        record_move_cols_reinserted(stats.reinserted);
        pairs
    }
    /// Deletes the rows in `spans` (`(first, count)`, ascending and disjoint) and closes the gaps
    /// in one pass: each later cell moves up once by the number of deleted rows above it.
    pub fn delete_rows(&mut self, spans: &[(u32, u32)]) {
        self.delete_lines(spans, true);
    }
    /// Column form of [`CellStore::delete_rows`].
    pub fn delete_cols(&mut self, spans: &[(u32, u32)]) {
        self.delete_lines(spans, false);
    }
    fn delete_lines(&mut self, spans: &[(u32, u32)], rows: bool) {
        let Some(&(first, _)) = spans.first() else { return };
        // Lines deleted before the end of each span, for mapping a kept line to its new place.
        let mut before = Vec::with_capacity(spans.len());
        let mut total = 0u32;
        for &(_, count) in spans {
            total = total.saturating_add(count);
            before.push(total);
        }
        let map = |v: u32| -> Option<u32> {
            let i = spans.partition_point(|&(at, _)| at <= v);
            let Some(i) = i.checked_sub(1) else { return Some(v) };
            let (at, count) = spans.get(i).copied().unwrap_or_default();
            if v - at < count { None } else { Some(v - before.get(i).copied().unwrap_or_default()) }
        };
        let keys: Vec<CellRef> = if rows {
            let r = RangeRef::new(CellRef::new(first, 0), CellRef::new(gridcraft_core::MAX_ROWS - 1, gridcraft_core::MAX_COLS - 1));
            self.iter_range(r).map(|(c, _)| c).collect()
        } else {
            self.iter().filter(|(c, _)| c.col >= first).map(|(c, _)| c).collect()
        };
        let moved: Vec<(CellRef, Cell)> = keys.into_iter().filter_map(|c| self.remove(c).map(|cell| (c, cell))).collect();
        for (c, cell) in moved {
            let to = if rows { map(c.row).map(|r| CellRef::new(r, c.col)) } else { map(c.col).map(|x| CellRef::new(c.row, x)) };
            if let Some(to) = to {
                self.set(to, cell);
            }
        }
    }
    /// Shifts cells within rows `r0..=r1` and columns `>= from` horizontally (Insert/Delete Cells
    /// with shift right/left).
    pub fn shift_cols_in_rows(&mut self, r0: u32, r1: u32, from: u32, delta: i64) {
        let r = RangeRef::new(CellRef::new(r0, from), CellRef::new(r1, gridcraft_core::MAX_COLS - 1));
        let moved = self.take_rows(r.start.row..=r.end.row, r.start.col..=r.end.col);
        self.put_rows(moved.into_iter().map(|(row, cols)| (row, shift_keys(cols, delta))));
    }
    /// Shifts cells within columns `c0..=c1` and rows `>= from` vertically.
    pub fn shift_rows_in_cols(&mut self, c0: u32, c1: u32, from: u32, delta: i64) {
        // Cell by cell: the moved cells sit between columns that stay, so moving row maps
        // measured no faster here (#3575).
        let range = RangeRef::new(CellRef::new(from, c0), CellRef::new(gridcraft_core::MAX_ROWS - 1, c1));
        for (c, cell) in self.take_range(range) {
            if let Some(nr) = shifted(c.row, delta, gridcraft_core::MAX_ROWS) {
                self.set(CellRef::new(nr, c.col), cell);
            }
        }
    }
    /// Removes the cells in `rows` x `cols` and returns them grouped by row, in row order. Moves
    /// whole column maps (or the split-off part of one) instead of removing cell by cell, and only
    /// copies bands that hold a cell in the block, so snapshots keep sharing the others.
    fn take_rows(&mut self, rows: RangeInclusive<u32>, cols: RangeInclusive<u32>) -> Vec<(u32, BTreeMap<u32, Cell>)> {
        let (r0, r1, c0, c1) = (*rows.start(), *rows.end(), *cols.start(), *cols.end());
        let mut out = Vec::new();
        if r0 > r1 || c0 > c1 {
            return out;
        }
        let whole_rows = c0 == 0 && c1 == u32::MAX;
        let keys: Vec<u32> = self
            .bands
            .range(r0 / BAND..=r1 / BAND)
            .filter(|(_, band)| band.rows.range(r0..=r1).any(|(_, row)| row.range(c0..=c1).next().is_some()))
            .map(|(k, _)| *k)
            .collect();
        for key in keys {
            let Some(band) = self.bands.get_mut(&key) else { continue };
            let inside = |row: Option<&u32>| row.is_some_and(|r| (r0..=r1).contains(r));
            if whole_rows && inside(band.rows.keys().next()) && inside(band.rows.keys().next_back()) {
                // The whole band moves: no splitting.
                let Some(band) = self.bands.remove(&key) else { continue };
                for (row, taken) in Arc::unwrap_or_clone(band).rows {
                    self.len -= taken.len();
                    for cell in taken.values() {
                        self.shift_counts(Some(cell_counts(cell)), false);
                    }
                    record_rows_taken(taken.len());
                    out.push((row, taken));
                }
                continue;
            }
            let band = Arc::make_mut(band);
            let mut lost: Vec<Counts> = Vec::new();
            let mut block = band.rows.split_off(&r0);
            let mut tail = match r1.checked_add(1) {
                Some(next) => block.split_off(&next),
                None => BTreeMap::new(),
            };
            for (row, mut kept) in block {
                let taken = if whole_rows {
                    std::mem::take(&mut kept)
                } else if c1.checked_add(1).is_none_or(|next| kept.range(next..).next().is_none()) {
                    // Nothing right of the block: one split.
                    kept.split_off(&c0)
                } else {
                    let mut taken = BTreeMap::new();
                    for (col, cell) in kept.extract_if(c0..=c1, |_, _| true) {
                        taken.insert(col, cell);
                    }
                    taken
                };
                if !kept.is_empty() {
                    band.rows.insert(row, kept);
                }
                if !taken.is_empty() {
                    self.len -= taken.len();
                    lost.extend(taken.values().map(cell_counts));
                    record_rows_taken(taken.len());
                    out.push((row, taken));
                }
            }
            band.rows.append(&mut tail);
            if band.rows.is_empty() {
                self.bands.remove(&key);
            }
            for counts in lost {
                self.shift_counts(Some(counts), false);
            }
        }
        out
    }
    /// Stores rows of cells (each row at most once) the way `set` stores each cell: a cell
    /// replaces what is there, and a blank cell clears its destination instead of being stored.
    /// A row with nothing stored yet takes the whole map. Rows in order share one band lookup.
    fn put_rows(&mut self, rows: impl Iterator<Item = (u32, BTreeMap<u32, Cell>)>) {
        let mut rows = rows.peekable();
        let mut group = Vec::new();
        while let Some((first, cols)) = rows.next() {
            let key = first / BAND;
            group.clear();
            group.push((first, cols));
            while let Some(next) = rows.next_if(|(row, _)| row / BAND == key) {
                group.push(next);
            }
            // Leave the band shared when only blank cells land on empty positions.
            let existing = self.bands.get(&key);
            let writes = group.iter().any(|(row, cols)| {
                let dest = existing.and_then(|band| band.rows.get(row));
                cols.iter().any(|(col, cell)| !cell.is_blank() || dest.is_some_and(|d| d.contains_key(col)))
            });
            if !writes {
                continue;
            }
            let band = Arc::make_mut(self.bands.entry(key).or_default());
            let mut lost: Vec<Counts> = Vec::new();
            let mut gained: Vec<Counts> = Vec::new();
            for (row, mut cols) in group.drain(..) {
                record_rows_put(cols.len());
                match band.rows.entry(row) {
                    Entry::Vacant(slot) => {
                        if cols.values().any(Cell::is_blank) {
                            cols.retain(|_, cell| !cell.is_blank());
                        }
                        if !cols.is_empty() {
                            self.len += cols.len();
                            gained.extend(cols.values().map(cell_counts));
                            slot.insert(cols);
                        }
                    }
                    Entry::Occupied(mut slot) => {
                        let dest = slot.get_mut();
                        for (col, cell) in cols {
                            if cell.is_blank() {
                                if let Some(old) = dest.remove(&col) {
                                    self.len -= 1;
                                    lost.push(cell_counts(&old));
                                }
                            } else {
                                let counts = cell_counts(&cell);
                                match dest.insert(col, cell) {
                                    None => self.len += 1,
                                    Some(old) => lost.push(cell_counts(&old)),
                                }
                                gained.push(counts);
                            }
                        }
                        if dest.is_empty() {
                            slot.remove();
                        }
                    }
                }
            }
            if band.rows.is_empty() {
                self.bands.remove(&key);
            }
            for counts in lost {
                self.shift_counts(Some(counts), false);
            }
            for counts in gained {
                self.shift_counts(Some(counts), true);
            }
        }
    }
}

/// `at + delta` when it lies in `0..limit`.
fn shifted(at: u32, delta: i64, limit: u32) -> Option<u32> {
    let to = (at as i64).checked_add(delta)?;
    if (0..limit as i64).contains(&to) { Some(to as u32) } else { None }
}

/// The cells of one row with their columns moved by `delta`; cells that would leave the sheet are
/// dropped.
fn shift_keys(cols: BTreeMap<u32, Cell>, delta: i64) -> BTreeMap<u32, Cell> {
    let mut out = BTreeMap::new();
    for (col, cell) in cols {
        if let Some(c) = shifted(col, delta, gridcraft_core::MAX_COLS) {
            out.insert(c, cell);
        }
    }
    out
}

/// Where a column of the sheet lands when the `count` columns standing at `from` (ending at
/// `end`) are laid down at `to`; every other column of the window moves the other way.
fn block_col(v: u32, from: u32, end: u32, count: u32, to: u32) -> u32 {
    if v >= from && v < end {
        to + (v - from)
    } else if to > from && v >= end && v < to.saturating_add(count) {
        v - count
    } else if to < from && v >= to && v < from {
        v + count
    } else {
        v
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Formula;
    use gridcraft_core::{MAX_COLS, MAX_ROWS, Value};

    fn c(r: u32, col: u32) -> CellRef {
        CellRef::new(r, col)
    }

    #[test]
    fn set_get_remove() -> Result<(), Box<dyn std::error::Error>> {
        let mut s = CellStore::new();
        s.set(c(0, 0), Cell::value(1.0.into()));
        s.set(c(100, 5), Cell::value("x".into()));
        assert_eq!(s.len(), 2);
        assert_eq!(s.get(c(100, 5)).map(|x| x.value.clone()), Some(Value::from("x")));
        assert_eq!(s.used_range().ok_or("none")?.a1(), "A1:F101");
        s.set(c(0, 0), Cell::default());
        assert_eq!(s.len(), 1);
        assert!(s.remove(c(100, 5)).is_some());
        assert!(s.is_empty());
        assert!(s.used_range().is_none());
        Ok(())
    }

    #[test]
    fn derived_counts_follow_the_cells() -> Result<(), Box<dyn std::error::Error>> {
        let mut s = CellStore::new();
        assert_eq!((s.python_cells(), s.array_formulas()), (Some(0), Some(0)));
        let python = Cell { py: Some(Arc::new(crate::PyCode::new("xl(\"A1\")"))), ..Default::default() };
        s.set(c(0, 0), python);
        let mut array = Formula::new("=A1:B1*2");
        array.array = Some(RangeRef::new(c(0, 2), c(1, 3)));
        s.set(c(1, 2), Cell { formula: Some(Arc::new(array)), ..Default::default() });
        assert_eq!((s.python_cells(), s.array_formulas()), (Some(1), Some(1)));
        // The moving paths keep them: a shift takes the cells out and puts them back.
        s.shift_rows(0, 4);
        s.shift_cols(0, 1);
        assert_eq!((s.python_cells(), s.array_formulas()), (Some(1), Some(1)));
        // An in-place edit could have changed either; counting once remembers both.
        s.get_mut(c(4, 1)).ok_or("none")?;
        assert_eq!((s.python_cells(), s.array_formulas()), (None, None));
        assert_eq!(s.count_python_cells(), 1);
        assert_eq!(s.count_array_formulas(), 1);
        assert_eq!((s.python_cells(), s.array_formulas()), (Some(1), Some(1)));
        // Removing the cells takes their counts out; a blank store knows it holds none.
        s.set(c(4, 1), Cell::default());
        s.set(c(5, 3), Cell::default());
        assert_eq!((s.python_cells(), s.array_formulas()), (Some(0), Some(0)));
        Ok(())
    }

    #[test]
    fn cow_snapshots() -> Result<(), Box<dyn std::error::Error>> {
        let mut s = CellStore::new();
        for r in 0..1000 {
            s.set(c(r, 0), Cell::value((r as f64).into()));
        }
        let snap = s.clone();
        s.set(c(5, 0), Cell::value(99.0.into()));
        assert_eq!(snap.get(c(5, 0)).ok_or("none")?.value, Value::Number(5.0));
        assert_eq!(s.get(c(5, 0)).ok_or("none")?.value, Value::Number(99.0));
        Ok(())
    }

    #[test]
    fn diff_visits_changed_bands() {
        let mut s = CellStore::new();
        for r in 0..1000 {
            s.set(c(r, 0), Cell::value((r as f64).into()));
        }
        let snap = s.clone();
        assert!(s.diff(&snap).is_empty());
        s.set(c(5, 0), Cell::value(99.0.into()));
        s.set(c(700, 3), Cell::value("new".into()));
        s.remove(c(900, 0));
        assert_eq!(snap.diff(&s), [c(5, 0), c(700, 3), c(900, 0)]);
    }

    #[test]
    fn range_iteration_order() -> Result<(), Box<dyn std::error::Error>> {
        let mut s = CellStore::new();
        s.set(c(70, 2), Cell::value(3.0.into()));
        s.set(c(1, 1), Cell::value(1.0.into()));
        s.set(c(1, 3), Cell::value(2.0.into()));
        s.set(c(500, 0), Cell::value(4.0.into()));
        let v: Vec<f64> =
            s.iter_range(RangeRef::parse("A1:D100").ok_or("none")?).map(|(_, x)| x.value.as_f64()).collect::<Option<_>>().ok_or("none")?;
        assert_eq!(v, [1.0, 2.0, 3.0]);
        Ok(())
    }

    #[test]
    fn shifting() {
        let mut s = CellStore::new();
        s.set(c(2, 0), Cell::value(1.0.into()));
        s.set(c(5, 0), Cell::value(2.0.into()));
        s.shift_rows(3, 2);
        assert!(s.get(c(7, 0)).is_some());
        assert!(s.get(c(2, 0)).is_some());
        s.shift_cols(0, 1);
        assert!(s.get(c(7, 1)).is_some());
    }

    /// The per-cell algorithms the shifts used before they moved whole rows (#3575), kept as the
    /// reference the structural versions must match cell for cell.
    mod per_cell {
        use super::*;

        fn reset(s: &mut CellStore, moved: Vec<(CellRef, Cell)>, to: impl Fn(CellRef) -> Option<CellRef>) {
            for (at, cell) in moved {
                if let Some(at) = to(at) {
                    s.set(at, cell);
                }
            }
        }
        fn row_by(delta: i64) -> impl Fn(CellRef) -> Option<CellRef> {
            move |at| {
                let r = at.row as i64 + delta;
                (0..MAX_ROWS as i64).contains(&r).then(|| CellRef::new(r as u32, at.col))
            }
        }
        fn col_by(delta: i64) -> impl Fn(CellRef) -> Option<CellRef> {
            move |at| {
                let c = at.col as i64 + delta;
                (0..MAX_COLS as i64).contains(&c).then(|| CellRef::new(at.row, c as u32))
            }
        }
        pub fn take_range(s: &mut CellStore, r: RangeRef) -> Vec<(CellRef, Cell)> {
            let keys: Vec<CellRef> = s.iter_range(r).map(|(c, _)| c).collect();
            keys.into_iter().filter_map(|c| s.remove(c).map(|cell| (c, cell))).collect()
        }
        pub fn shift_rows(s: &mut CellStore, from: u32, delta: i64) {
            let keys: Vec<CellRef> = s.iter().filter(|(c, _)| c.row >= from).map(|(c, _)| c).collect();
            let moved = keys.into_iter().filter_map(|c| s.remove(c).map(|cell| (c, cell))).collect();
            reset(s, moved, row_by(delta));
        }
        pub fn shift_cols(s: &mut CellStore, from: u32, delta: i64) {
            let keys: Vec<CellRef> = s.iter().filter(|(c, _)| c.col >= from).map(|(c, _)| c).collect();
            let moved = keys.into_iter().filter_map(|c| s.remove(c).map(|cell| (c, cell))).collect();
            reset(s, moved, col_by(delta));
        }
        pub fn shift_cols_in_rows(s: &mut CellStore, r0: u32, r1: u32, from: u32, delta: i64) {
            let moved = take_range(s, RangeRef::new(CellRef::new(r0, from), CellRef::new(r1, MAX_COLS - 1)));
            reset(s, moved, col_by(delta));
        }
        pub fn shift_rows_in_cols(s: &mut CellStore, c0: u32, c1: u32, from: u32, delta: i64) {
            let moved = take_range(s, RangeRef::new(CellRef::new(from, c0), CellRef::new(MAX_ROWS - 1, c1)));
            reset(s, moved, row_by(delta));
        }
    }

    struct Lcg(u64);
    impl Lcg {
        fn below(&mut self, n: u64) -> u64 {
            self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            (self.0 >> 33) % n.max(1)
        }
        fn pick<T: Copy>(&mut self, xs: &[T]) -> T {
            xs[self.below(xs.len() as u64) as usize]
        }
    }

    /// A position near a band edge, the sheet edge, or anywhere below `max`.
    fn coord(rng: &mut Lcg, max: u32, edges: &[u32]) -> u32 {
        match rng.below(3) {
            0 => rng.pick(edges).min(max - 1),
            1 => max - 1 - rng.below(70.min(max as u64)) as u32,
            _ => rng.below(max as u64) as u32,
        }
    }

    /// Random store with values, styled-only cells, a few cells off the grid, and blank cells left
    /// behind by `get_mut` (which `set` never stores, but the old shifts dropped and let clear
    /// their destination).
    fn random_store(rng: &mut Lcg, max_r: u32, max_c: u32) -> CellStore {
        let row_edges = [0, 1, 62, 63, 64, 65, 127, 128, 129, 191, 192, MAX_ROWS - 64, MAX_ROWS - 1];
        let col_edges = [0, 1, 2, 63, 64, 65, MAX_COLS - 2, MAX_COLS - 1];
        let mut s = CellStore::new();
        for _ in 0..rng.below(300) {
            let mut at = CellRef::new(coord(rng, max_r, &row_edges), coord(rng, max_c, &col_edges));
            // Now and then a cell outside the grid (`set` does not check): the shifts must treat
            // it as the old code did.
            match rng.below(60) {
                0 => at.row = MAX_ROWS + rng.below(3) as u32,
                1 => at.col = MAX_COLS + rng.below(3) as u32,
                _ => {}
            }
            let cell = match rng.below(5) {
                0 => Cell { style: crate::style::StyleId(1 + rng.below(3) as u32), ..Cell::default() },
                1 => Cell::value(Value::from("t")),
                _ => Cell::value(Value::Number(rng.below(1000) as f64)),
            };
            s.set(at, cell);
            if rng.below(8) == 0
                && let Some(cell) = s.get_mut(at)
            {
                *cell = Cell::default();
            }
        }
        s
    }

    fn assert_same(new: &CellStore, old: &CellStore, base: &CellStore, base_copy: &CellStore, what: &str) {
        assert_eq!(new, old, "{what}");
        assert_eq!(new.len(), new.iter().count(), "{what}: len");
        assert!(new.iter().map(|(c, x)| (c, x.clone())).eq(old.iter().map(|(c, x)| (c, x.clone()))), "{what}: iteration");
        assert!(new.bands.values().all(|b| !b.rows.is_empty() && b.rows.values().all(|r| !r.is_empty())), "{what}: empty band or row");
        // Copy-on-write: every band the old code left shared with the snapshot stays shared.
        for (k, b) in &base.bands {
            if old.bands.get(k).is_some_and(|o| Arc::ptr_eq(o, b)) {
                assert!(new.bands.get(k).is_some_and(|n| Arc::ptr_eq(n, b)), "{what}: band {k} copied");
            }
        }
        assert_eq!(base, base_copy, "{what}: snapshot changed");
    }

    #[test]
    fn structural_shifts_match_per_cell_shifts() {
        let mut rng = Lcg(3575);
        let deltas = [0i64, 1, -1, 2, -2, 63, -63, 64, -64, 65, -65, 128, -128, 1000, -1000, MAX_ROWS as i64, -(MAX_ROWS as i64)];
        let row_edges = [0, 1, 63, 64, 65, 127, 128, MAX_ROWS - 1, MAX_ROWS];
        let col_edges = [0, 1, 63, 64, 65, MAX_COLS - 1, MAX_COLS];
        for trial in 0..3000 {
            let max_r = [200, 5000, MAX_ROWS][trial % 3];
            let max_c = [30, MAX_COLS][trial / 3 % 2];
            let mut base = random_store(&mut rng, max_r, max_c);
            for step in 0..4 {
                let snapshot = base.clone();
                let (mut new, mut old) = (base.clone(), base.clone());
                let delta = if rng.below(2) == 0 { rng.pick(&deltas) } else { rng.below(301) as i64 - 150 };
                let row = if rng.below(2) == 0 { rng.pick(&row_edges) } else { rng.below(max_r as u64 + 1) as u32 };
                let col = if rng.below(2) == 0 { rng.pick(&col_edges) } else { rng.below(max_c as u64 + 1) as u32 };
                let (row2, col2) = (rng.below(max_r as u64 + 1) as u32, rng.below(max_c as u64 + 1) as u32);
                let op = rng.below(5);
                match op {
                    0 => {
                        new.shift_rows(row, delta);
                        per_cell::shift_rows(&mut old, row, delta);
                    }
                    1 => {
                        new.shift_cols(col, delta);
                        per_cell::shift_cols(&mut old, col, delta);
                    }
                    2 => {
                        new.shift_cols_in_rows(row, row2, col, delta);
                        per_cell::shift_cols_in_rows(&mut old, row, row2, col, delta);
                    }
                    3 => {
                        new.shift_rows_in_cols(col, col2, row, delta);
                        per_cell::shift_rows_in_cols(&mut old, col, col2, row, delta);
                    }
                    _ => {
                        let r = RangeRef::new(CellRef::new(row, col), CellRef::new(row2, col2));
                        assert_eq!(new.take_range(r), per_cell::take_range(&mut old, r), "trial {trial} step {step}: taken cells");
                    }
                }
                let what = format!("trial {trial} step {step} op {op} row {row}..{row2} col {col}..{col2} delta {delta}");
                assert_same(&new, &old, &base, &snapshot, &what);
                base = new;
            }
        }
    }

    #[test]
    fn off_grid_cells_right_of_a_block_stay_put() {
        let mut s = CellStore::new();
        for col in [0, 5, MAX_COLS - 1, MAX_COLS + 1] {
            s.set(c(3, col), Cell::value((col as f64).into()));
        }
        let mut old = s.clone();
        s.shift_cols_in_rows(3, 3, 0, 1);
        per_cell::shift_cols_in_rows(&mut old, 3, 3, 0, 1);
        assert_eq!(s, old);
        assert_eq!(s.get(c(3, MAX_COLS + 1)).map(|x| x.value.clone()), Some(Value::Number((MAX_COLS + 1) as f64)));
        let r = RangeRef::rows(3, 3);
        assert_eq!(s.take_range(r), per_cell::take_range(&mut old, r));
        assert_eq!(s, old);
    }

    #[test]
    fn moved_blank_cell_clears_its_destination() {
        let mut s = CellStore::new();
        s.set(c(3, 0), Cell::value(1.0.into()));
        s.set(c(5, 0), Cell::value(2.0.into()));
        s.set(c(5, 1), Cell::value(3.0.into()));
        if let Some(cell) = s.get_mut(c(5, 0)) {
            *cell = Cell::default();
        }
        s.shift_rows(5, -2);
        assert!(s.get(c(3, 0)).is_none());
        assert_eq!(s.get(c(3, 1)).map(|x| x.value.clone()), Some(Value::Number(3.0)));
        assert_eq!(s.len(), 1);
    }

    /// The three steps a column move took before the store moved its window in one pass: make room
    /// at `before`, take the block out and lay it down there, close the hole it left.
    mod three_steps {
        use super::*;

        pub fn move_cols(s: &mut CellStore, from: u32, count: u32, to: u32) {
            let before = if to >= from { to + count } else { to };
            let moved_from = if before <= from { from + count } else { from };
            per_cell::shift_cols(s, before, i64::from(count));
            let moved = per_cell::take_range(s, RangeRef::cols(moved_from, moved_from + count - 1));
            for (at, cell) in moved {
                s.set(CellRef::new(at.row, before + (at.col - moved_from)), cell);
            }
            per_cell::shift_cols(s, moved_from + count, -i64::from(count));
        }
    }

    #[test]
    fn a_column_move_lands_where_its_three_steps_do() {
        // The app's `sheet.moveColumns B:C before I`: the block ends at G:H, the columns between
        // move two to the left and the columns right of the window stay.
        let mut s = CellStore::new();
        for col in 0..12 {
            s.set(c(1, col), Cell::value((col as f64).into()));
            s.set(c(300, col), Cell::value((col as f64 + 100.0).into()));
        }
        let mut old = s.clone();
        let pairs = s.move_cols(1, 2, 6);
        three_steps::move_cols(&mut old, 1, 2, 6);
        assert_eq!(s, old);
        assert_eq!(s.len(), 24, "a permutation keeps every cell");
        // The window's cells were named, the columns outside it were not.
        assert_eq!(pairs.len(), 2 * 7);
        assert!(pairs.iter().all(|(at, _)| at.row == 1 || at.row == 300));
        // B:C landed at G:H and D:H moved two left.
        for (from, to) in [(1, 6), (2, 7), (3, 1), (4, 2), (5, 3), (6, 4), (7, 5)] {
            assert_eq!(s.get(c(1, to)).map(|x| x.value.clone()), Some(Value::Number(from as f64)), "column {from}");
        }
        // A move the other way, and one that only touches one side.
        for (from, count, to) in [(3, 2, 1), (0, 1, 4), (6, 3, 0), (2, 1, 11)] {
            let mut s = CellStore::new();
            for col in 0..12 {
                s.set(c(0, col), Cell::value((col as f64).into()));
            }
            let mut old = s.clone();
            s.move_cols(from, count, to);
            three_steps::move_cols(&mut old, from, count, to);
            assert_eq!(s, old, "move {from}:{count} before {to}");
        }
    }

    /// A column move permutes each touched row's columns in place: the window's cells are not
    /// taken out of the store and put back (`take_rows`/`put_rows` stay at zero), and a band with
    /// nothing in the window stays shared with a snapshot.
    #[test]
    fn a_column_move_permutes_each_row_in_place() {
        let mut s = CellStore::new();
        for row in 0..64 {
            for col in 0..12 {
                s.set(c(row, col), Cell::value((col as f64).into()));
            }
        }
        s.set(c(300, 0), Cell::value(1.0.into()));
        s.set(c(300, 10), Cell::value(2.0.into()));
        let snap = s.clone();
        reset_rows_moved();
        let pairs = s.move_cols(1, 2, 6);
        assert_eq!((rows_taken_cells(), rows_put_cells()), (0, 0), "a column move keeps every cell in its row");
        assert_eq!(pairs.len(), 64 * 7);
        assert!(!Arc::ptr_eq(&s.bands[&0], &snap.bands[&0]), "the band the window moved is the edited one");
        assert!(Arc::ptr_eq(&s.bands[&4], &snap.bands[&4]), "a band with nothing in the window stays shared");
        assert_eq!(s.get(c(300, 0)).map(|x| x.value.clone()), Some(Value::Number(1.0)));
        assert_eq!(s.get(c(300, 10)).map(|x| x.value.clone()), Some(Value::Number(2.0)));
    }

    /// A dense row rotates its window values among the keys already in its row map: only a
    /// sparse row still extracts its cells from the tree and stores them back.
    #[test]
    fn a_dense_column_move_rotates_its_values_in_place() {
        let mut s = CellStore::new();
        for row in 0..64 {
            for col in 0..12 {
                s.set(c(row, col), Cell::value((col as f64).into()));
            }
        }
        // One sparse row: two window columns, so it still extracts and stores its cells back.
        s.set(c(70, 1), Cell::value(10.0.into()));
        s.set(c(70, 7), Cell::value(20.0.into()));
        let mut old = s.clone();
        reset_move_cols_counters();
        let pairs = s.move_cols(1, 2, 6);
        assert_eq!(move_cols_in_place_rows(), 64, "the dense rows rotate their values where they are");
        assert_eq!(move_cols_fused_rows(), 64, "each dense row gathers its window from one mutable walk");
        assert_eq!(move_cols_reinserted_cells(), 2, "only the sparse row's two cells go back through the tree");
        assert_eq!(pairs.len(), 64 * 7 + 2);
        three_steps::move_cols(&mut old, 1, 2, 6);
        assert_eq!(s, old);
        assert_eq!(s.get(c(70, 6)).map(|x| x.value.clone()), Some(Value::Number(10.0)));
        assert_eq!(s.get(c(70, 5)).map(|x| x.value.clone()), Some(Value::Number(20.0)));
    }

    /// A window wider than the inline buffer keeps the per-column lookup path for its dense rows:
    /// the move lands where the three steps do, and no dense row claims the fused walk.
    #[test]
    fn a_wide_column_move_keeps_the_lookup_path() {
        let mut s = CellStore::new();
        for row in 0..8 {
            for col in 0..60 {
                s.set(c(row, col), Cell::value((col as f64).into()));
            }
        }
        let mut old = s.clone();
        reset_move_cols_counters();
        let pairs = s.move_cols(1, 2, 40);
        assert_eq!(move_cols_in_place_rows(), 8, "the dense rows still rotate in place");
        assert_eq!(move_cols_fused_rows(), 0, "a 41-column window is wider than the inline buffer");
        assert_eq!(move_cols_reinserted_cells(), 0);
        assert_eq!(pairs.len(), 8 * 41);
        three_steps::move_cols(&mut old, 1, 2, 40);
        assert_eq!(s, old);
    }

    /// A store above the parallel threshold splits its touched bands across workers: every worker
    /// contributes its dense rows and pairs in band order, and the result is the three steps'.
    #[test]
    fn a_large_column_move_splits_its_bands_across_workers() {
        let mut s = CellStore::new();
        for row in 0..360 {
            for col in 0..12 {
                s.set(c(row, col), Cell::value((col as f64).into()));
            }
        }
        s.set(c(500, 1), Cell::value(10.0.into()));
        s.set(c(500, 10), Cell::value(20.0.into()));
        let mut old = s.clone();
        reset_move_cols_counters();
        let pairs = s.move_cols(1, 2, 6);
        assert!(move_cols_parallel_chunks() > 1, "a 4 320-cell store splits its bands across workers");
        assert_eq!(move_cols_fused_rows(), 360, "each dense row gathers its window from one mutable walk");
        assert_eq!(move_cols_in_place_rows(), 360);
        assert_eq!(move_cols_reinserted_cells(), 1, "only the sparse row's window cell goes back through the tree");
        assert_eq!(pairs.len(), 360 * 7 + 1);
        three_steps::move_cols(&mut old, 1, 2, 6);
        assert_eq!(s, old);
    }

    #[test]
    fn a_column_move_matches_its_three_steps_on_random_stores() {
        let mut rng = Lcg(5502);
        for trial in 0..2000 {
            let mut base = random_store(&mut rng, 640, 30);
            // A truly blank cell is invisible content, and the three steps re-stored every cell
            // right of the window, which dropped the blanks there; the one-pass move leaves a
            // cell whose column does not change where it is. Comparing cells means no blanks.
            let blanks: Vec<CellRef> = base.iter().filter(|(_, cell)| cell.is_blank()).map(|(at, _)| at).collect();
            for at in blanks {
                base.remove(at);
            }
            // The window is inside the sheet, and the store holds no cell off the grid: the three
            // steps drop one the per-cell `set` sees (the command refuses such a move anyway),
            // and the one-pass move leaves it where it is.
            let off: Vec<CellRef> = base.iter().filter(|(at, _)| !at.is_valid()).map(|(at, _)| at).collect();
            for at in off {
                base.remove(at);
            }
            let from = rng.below(28) as u32;
            let count = 1 + rng.below(4.min(30 - from as u64)) as u32;
            let to = rng.below(30 - count as u64 + 1) as u32;
            if from == to {
                continue;
            }
            let snapshot = base.clone();
            let (mut new, mut old) = (base.clone(), base.clone());
            let pairs = new.move_cols(from, count, to);
            three_steps::move_cols(&mut old, from, count, to);
            let what = format!("trial {trial}: move {from}:{count} before {to}");
            // Name the first cell that differs, not two whole stores: the message is the case.
            let differs = |at: CellRef| new.get(at).cloned() != old.get(at).cloned();
            let named = new.iter().map(|(at, _)| at).chain(old.iter().map(|(at, _)| at));
            if let Some(at) = named.into_iter().find(|at| differs(*at)) {
                panic!("{what}: {at:?} is {:?} but the three steps leave {:?}", new.get(at), old.get(at));
            }
            assert_same(&new, &old, &base, &snapshot, &what);
            // Every named cell is one the move moved, and every moved cell is named once.
            let mut named = pairs.clone();
            named.sort_unstable();
            named.dedup();
            assert_eq!(named, pairs, "{what}: named twice");
            for (at, to) in &pairs {
                assert_eq!(snapshot.get(*at).map(|x| x.value.clone()), new.get(*to).map(|x| x.value.clone()), "{what}: {at:?} lands on {to:?}");
            }
            let moved = snapshot.iter().filter(|(at, _)| block_col(at.col, from, from + count, count, to) != at.col).count();
            assert_eq!(pairs.len(), moved, "{what}: named cells");
        }
    }

    #[test]
    fn shifting_keeps_untouched_bands_shared() {
        let mut s = CellStore::new();
        for r in 0..256 {
            s.set(c(r, 0), Cell::value((r as f64).into()));
        }
        s.set(c(200, 5), Cell::value("x".into()));
        let snap = s.clone();
        s.shift_rows(130, 1);
        assert!(Arc::ptr_eq(&s.bands[&0], &snap.bands[&0]));
        assert!(Arc::ptr_eq(&s.bands[&1], &snap.bands[&1]));
        s.shift_cols(5, 1);
        assert!(Arc::ptr_eq(&s.bands[&0], &snap.bands[&0]));
        assert_eq!(s.get(c(201, 6)).map(|x| x.value.clone()), Some(Value::from("x")));
    }
}
