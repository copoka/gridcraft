//! Copy-on-write sparse cell storage.
//!
//! Cells live in bands of 64 rows, each band behind an `Arc`. Cloning a store (an undo snapshot)
//! copies only the band pointers; editing a cell copies just its band.

use std::collections::BTreeMap;
use std::collections::btree_map::Entry;
use std::ops::{Bound, RangeBounds, RangeInclusive};
use std::sync::Arc;

use gridcraft_core::{CellRef, RangeRef};
use serde::de::{MapAccess, Visitor};
use serde::ser::SerializeMap;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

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

/// The smallest store whose undo-history charge is split across parked workers: the charge walks
/// every cell of the changed bands, and a large sheet pays more for the walk than the handoff.
#[cfg(not(target_arch = "wasm32"))]
const RETAINED_PARALLEL_MIN: usize = 4096;

#[cfg(any(test, feature = "test-support"))]
thread_local! {
    static ROWS_TAKEN_CELLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static ROWS_PUT_CELLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static CELL_UPDATES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static HINTED_REWRITE_CELLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static HINTED_BAND_COPIES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static MOVE_COLS_IN_PLACE_ROWS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static MOVE_COLS_FUSED_ROWS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static MOVE_COLS_PARALLEL_CHUNKS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static MOVE_COLS_REINSERTED_CELLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static MOVE_COLS_PAIR_SLACK: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static MOVE_COLS_COPIED_BANDS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static PARALLEL_HINT_CHUNKS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static HINTED_ROW_LOOKUPS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static HINTED_ROW_WALKS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static HINTED_QUEUE_CLAIMS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static HINTED_POOL_JOBS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static RETAINED_CHARGE_WORKERS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static USED_RANGE_SCANS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static USED_RANGE_CACHED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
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

#[cfg(any(test, feature = "test-support"))]
fn record_move_cols_pair_slack(n: usize) {
    MOVE_COLS_PAIR_SLACK.with(|count| count.set(count.get().saturating_add(n)));
}
#[cfg(not(any(test, feature = "test-support")))]
fn record_move_cols_pair_slack(_: usize) {}

#[cfg(any(test, feature = "test-support"))]
fn record_move_cols_copied_bands(n: usize) {
    MOVE_COLS_COPIED_BANDS.with(|count| count.set(count.get().saturating_add(n)));
}
#[cfg(not(any(test, feature = "test-support")))]
fn record_move_cols_copied_bands(_: usize) {}

#[cfg(any(test, feature = "test-support"))]
fn record_used_range_scan() {
    USED_RANGE_SCANS.with(|count| count.set(count.get().saturating_add(1)));
}
#[cfg(not(any(test, feature = "test-support")))]
fn record_used_range_scan() {}

#[cfg(any(test, feature = "test-support"))]
fn record_used_range_cached() {
    USED_RANGE_CACHED.with(|count| count.set(count.get().saturating_add(1)));
}
#[cfg(not(any(test, feature = "test-support")))]
fn record_used_range_cached() {}

/// `used_range` calls that walked the store's rows instead of answering from the remembered
/// column extent, since the last reset. Test-support only.
#[cfg(any(test, feature = "test-support"))]
pub fn used_range_scans() -> usize {
    USED_RANGE_SCANS.with(std::cell::Cell::get)
}

/// `used_range` calls that answered from the remembered column extent since the last reset.
/// Test-support only.
#[cfg(any(test, feature = "test-support"))]
pub fn used_range_cached() -> usize {
    USED_RANGE_CACHED.with(std::cell::Cell::get)
}

/// Starts [`used_range_scans`] and [`used_range_cached`] again from zero. Test-support only.
#[cfg(any(test, feature = "test-support"))]
pub fn reset_used_range_counters() {
    USED_RANGE_SCANS.with(|count| count.set(0));
    USED_RANGE_CACHED.with(|count| count.set(0));
}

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
/// with at least `MOVE_COLS_PARALLEL_MIN` cells splits its touched bands into small chunks claimed
/// from one shared queue by up to sixteen parked pool workers. Test-support only.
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

/// Pair slots a column move's pair buffers held beyond the pairs they produced (a dense row's
/// worker buffer sized to its window's moved columns leaves none), on this thread since the last
/// reset. Test-support only.
#[cfg(any(test, feature = "test-support"))]
pub fn move_cols_pair_slack() -> usize {
    MOVE_COLS_PAIR_SLACK.with(std::cell::Cell::get)
}

/// Touched bands a column move copied because they were still shared with a snapshot (the
/// undo snapshot's copy-on-write path) on this thread since the last reset. Test-support only.
#[cfg(any(test, feature = "test-support"))]
pub fn move_cols_copied_bands() -> usize {
    MOVE_COLS_COPIED_BANDS.with(std::cell::Cell::get)
}

/// Starts both column-move counters again from zero.
#[cfg(any(test, feature = "test-support"))]
pub fn reset_move_cols_counters() {
    MOVE_COLS_IN_PLACE_ROWS.with(|count| count.set(0));
    MOVE_COLS_FUSED_ROWS.with(|count| count.set(0));
    MOVE_COLS_PARALLEL_CHUNKS.with(|count| count.set(0));
    MOVE_COLS_REINSERTED_CELLS.with(|count| count.set(0));
    MOVE_COLS_PAIR_SLACK.with(|count| count.set(0));
    MOVE_COLS_COPIED_BANDS.with(|count| count.set(0));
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
fn record_hinted_pool_jobs(n: usize) {
    HINTED_POOL_JOBS.with(|count| count.set(count.get().saturating_add(n)));
}
#[cfg(not(any(test, feature = "test-support")))]
fn record_hinted_pool_jobs(_: usize) {}

/// Worker jobs a large hinted formula rewrite handed to the parked pool threads on this thread
/// since the last reset: the rewrite no longer spawns a scoped thread per call. Test-support
/// only.
#[cfg(any(test, feature = "test-support"))]
pub fn hinted_pool_jobs() -> usize {
    HINTED_POOL_JOBS.with(std::cell::Cell::get)
}

/// Starts [`hinted_pool_jobs`] again from zero.
#[cfg(any(test, feature = "test-support"))]
pub fn reset_hinted_pool_jobs() {
    HINTED_POOL_JOBS.with(|count| count.set(0));
}

#[cfg(any(test, feature = "test-support"))]
fn record_retained_charge_workers(n: usize) {
    RETAINED_CHARGE_WORKERS.with(|count| count.set(count.get().saturating_add(n)));
}
#[cfg(not(any(test, feature = "test-support")))]
fn record_retained_charge_workers(_: usize) {}

/// Parked workers a large undo-history charge (`retained_bytes_against`) ran its bands on since
/// the last reset; a small charge stays on this thread. Test-support only.
#[cfg(any(test, feature = "test-support"))]
pub fn retained_charge_workers() -> usize {
    RETAINED_CHARGE_WORKERS.with(std::cell::Cell::get)
}

/// Starts [`retained_charge_workers`] again from zero.
#[cfg(any(test, feature = "test-support"))]
pub fn reset_retained_charge_workers() {
    RETAINED_CHARGE_WORKERS.with(|count| count.set(0));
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
fn record_hinted_band_copy() {
    HINTED_BAND_COPIES.with(|count| count.set(count.get().saturating_add(1)));
}
#[cfg(not(any(test, feature = "test-support")))]
fn record_hinted_band_copy() {}

/// Bands a hinted rewrite copied because they were still shared with a snapshot (its
/// copy-on-write path) since the last reset. Test-support only.
#[cfg(any(test, feature = "test-support"))]
pub fn hinted_band_copies() -> usize {
    HINTED_BAND_COPIES.with(std::cell::Cell::get)
}

/// Starts [`hinted_band_copies`] again from zero.
#[cfg(any(test, feature = "test-support"))]
pub fn reset_hinted_band_copies() {
    HINTED_BAND_COPIES.with(|count| count.set(0));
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

impl ParallelHintedRewrite {
    fn absorb(&mut self, part: ParallelHintedRewrite) {
        self.read += part.read;
        self.replaced += part.replaced;
        self.adjusted += part.adjusted;
        self.row_lookups += part.row_lookups;
        self.row_walks += part.row_walks;
        self.claims += part.claims;
        self.array_delta += part.array_delta;
    }
}

/// One band a parallel hinted rewrite touches: its key, the range of its hints and the band taken
/// out of the store while the workers run.
type BandJob = (u32, std::ops::Range<usize>, Arc<Band>);

/// A band a worker of a parallel hinted rewrite hands back: its key and the rewritten band.
type RewrittenBand = (u32, Arc<Band>);

/// What one parked-pool worker of a hinted rewrite hands back: the bands it claimed and its
/// summed stats.
type HintedWorkerDone = (Vec<RewrittenBand>, ParallelHintedRewrite);

/// Runs the touched bands of a parallel hinted rewrite (up to sixteen parked pool workers, never
/// on wasm): each worker claims bands one at a time from a shared queue, so a worker the host
/// delays does not hold a fixed chunk's bands while the others idle, and the threads are the
/// pool's already-parked ones instead of a scoped thread per call. A single worker runs the jobs
/// on this thread. The caller gets the rewritten bands and the summed stats.
fn rewrite_jobs<F>(jobs: Vec<BandJob>, hints: &[CellRef], probe: Option<CellRef>, f: F) -> (Vec<RewrittenBand>, ParallelHintedRewrite)
where
    F: Fn(CellRef, &Formula) -> Option<Formula> + Send + Sync + 'static,
{
    #[cfg(target_arch = "wasm32")]
    let workers = 1usize;
    #[cfg(not(target_arch = "wasm32"))]
    let workers = pool::workers().min(jobs.len());
    if workers <= 1 {
        let mut stats = ParallelHintedRewrite::default();
        let mut rewritten = Vec::with_capacity(jobs.len());
        for (key, range, mut band) in jobs {
            stats.claims += 1;
            rewrite_band_parallel(&mut band, &hints[range], probe, &f, &mut stats);
            rewritten.push((key, band));
        }
        return (rewritten, stats);
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        record_parallel_chunks(workers);
        record_hinted_pool_jobs(workers);
        let hints: Arc<[CellRef]> = Arc::from(hints);
        let f = Arc::new(f);
        let queue: Arc<std::sync::Mutex<Vec<BandJob>>> = Arc::new(std::sync::Mutex::new(jobs));
        let (result_tx, result_rx) = std::sync::mpsc::channel::<HintedWorkerDone>();
        let mut boxes: Vec<Box<dyn FnOnce() + Send + 'static>> = Vec::with_capacity(workers);
        for _ in 0..workers {
            let queue = Arc::clone(&queue);
            let hints = Arc::clone(&hints);
            let f = Arc::clone(&f);
            let result_tx = result_tx.clone();
            boxes.push(Box::new(move || {
                let mut rewritten: Vec<RewrittenBand> = Vec::new();
                let mut stats = ParallelHintedRewrite::default();
                loop {
                    let next = {
                        let mut queue = queue.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                        queue.pop()
                    };
                    let Some((key, range, mut band)) = next else { break };
                    // A panic still hands the band back (its cells are not lost) before it
                    // unwinds; the pool's wrapper catches it and reports the job as done.
                    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        rewrite_band_parallel(&mut band, &hints[range], probe, &*f, &mut stats);
                    }));
                    stats.claims += 1;
                    rewritten.push((key, band));
                    if let Err(payload) = outcome {
                        let _ = result_tx.send((rewritten, stats));
                        std::panic::resume_unwind(payload);
                    }
                }
                let _ = result_tx.send((rewritten, stats));
            }));
        }
        drop(result_tx);
        pool::run(boxes);
        let mut rewritten = Vec::new();
        let mut stats = ParallelHintedRewrite::default();
        for (part, part_stats) in result_rx.try_iter() {
            rewritten.extend(part);
            stats.absorb(part_stats);
        }
        (rewritten, stats)
    }
    #[cfg(target_arch = "wasm32")]
    {
        let _ = (jobs, hints, probe, f);
        (Vec::new(), ParallelHintedRewrite::default())
    }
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
    record_hinted_band_copy();
    let band = Arc::make_mut(slot);
    let mut pending = changes.into_iter().peekable();
    while let Some((first, first_new)) = pending.next() {
        let row = first.row;
        stats.row_lookups += 1;
        let cols = band.rows.get_mut(&row);
        let mut store = |hint: CellRef, new: Formula, cols: &mut RowCols| {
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

/// One band's share of the undo-history charge: the band header, its rows and cells, and every
/// formula tree and value the newer band no longer shares with it. The next row's cells and this
/// row's are both sorted by column: one merge walk finds each cell's counterpart instead of a
/// lookup per cell.
fn retained_band_bytes(band: &Band, next: Option<&Band>) -> usize {
    use std::mem::size_of;

    let mut bytes = size_of::<Band>();
    for (row, cols) in &band.rows {
        bytes = bytes.saturating_add(size_of::<u32>() + 3 * size_of::<usize>());
        let mut next_iter = next.and_then(|b| b.rows.get(row)).map(|r| r.iter().peekable());
        for (col, cell) in cols.iter() {
            // Cells and BTreeMap nodes are duplicated with a cloned band even when
            // their formula/value Arcs are still shared with the next snapshot.
            bytes = bytes.saturating_add(size_of::<u32>() + size_of::<Cell>() + 3 * size_of::<usize>());
            let next_cell = next_iter.as_mut().and_then(|it| {
                while let Some(&(c, _)) = it.peek() {
                    if *c < *col {
                        it.next();
                    } else {
                        break;
                    }
                }
                match it.peek() {
                    Some(&(c, next)) if *c == *col => Some(next),
                    _ => None,
                }
            });
            if let Some(formula) = &cell.formula
                && !next_cell.and_then(|c| c.formula.as_ref()).is_some_and(|f| Arc::ptr_eq(f, formula))
            {
                bytes = bytes.saturating_add(size_of::<crate::cell::Formula>() + formula.text.len());
                let nodes = formula.with_expr(gridcraft_formula::Expr::node_count).unwrap_or(0);
                bytes = bytes.saturating_add(nodes.saturating_mul(size_of::<gridcraft_formula::Expr>()));
            }
            match &cell.value {
                gridcraft_core::Value::Text(text) if !next_cell.and_then(|c| c.value.as_text()).is_some_and(|t| std::ptr::eq(t, text.as_ref())) => {
                    bytes = bytes.saturating_add(text.len());
                }
                gridcraft_core::Value::Array(array)
                    if !next_cell.is_some_and(|c| matches!(&c.value, gridcraft_core::Value::Array(a) if Arc::ptr_eq(a, array))) =>
                {
                    bytes = bytes
                        .saturating_add(size_of::<gridcraft_core::Array>() + array.data.len().saturating_mul(size_of::<gridcraft_core::Value>()));
                }
                _ => {}
            }
        }
    }
    bytes
}

/// The most columns one row keeps inline before spilling to a sorted map: the app's dense sheet
/// row (ten columns in the measurement) stays inside its band node, so copying a band for a
/// snapshot costs no per-row allocation and the packed row is 568 bytes instead of 680.
const ROW_INLINE: usize = 10;

/// One row's packed inline columns (the first `len` slots are `Some`, the rest `None`).
type RowSlots = [Option<(u32, Cell)>; ROW_INLINE];

/// One row's cells, sorted by column: a packed inline array while it holds up to [`ROW_INLINE`]
/// columns and a `BTreeMap` beyond. Copying a band (a column move through a shared cell store, a
/// cloned sheet) walks the band's nodes instead of allocating a tree node for every row; a look
/// up binary searches the short prefix or the tree. The serialized shape stays the row's map of
/// columns to cells.
#[allow(clippy::large_enum_variant)] // the inline row is the point: it saves a heap map per row
enum RowCols {
    Inline { len: u8, cells: RowSlots },
    Heap(BTreeMap<u32, Cell>),
}

impl Default for RowCols {
    fn default() -> Self {
        RowCols::Inline { len: 0, cells: std::array::from_fn(|_| None) }
    }
}

impl Clone for RowCols {
    fn clone(&self) -> Self {
        match self {
            RowCols::Inline { len, cells } => {
                let n = *len as usize;
                RowCols::Inline { len: *len, cells: std::array::from_fn(|i| if i < n { cells[i].clone() } else { None }) }
            }
            RowCols::Heap(map) => RowCols::Heap(map.clone()),
        }
    }
}

impl std::fmt::Debug for RowCols {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_map().entries(self.iter()).finish()
    }
}

impl PartialEq for RowCols {
    fn eq(&self, other: &Self) -> bool {
        self.len() == other.len() && self.iter().zip(other.iter()).all(|((ca, a), (cb, b))| ca == cb && a == b)
    }
}

/// The key of a packed slot; a `None` slot only sits past `len` and never orders before a column.
fn slot_key(slot: &Option<(u32, Cell)>) -> u32 {
    match slot {
        Some((col, _)) => *col,
        None => u32::MAX,
    }
}

/// A range's bounds as owned values so both the inline and the heap path read them.
fn owned_bounds<R: RangeBounds<u32>>(range: R) -> (Bound<u32>, Bound<u32>) {
    let start = match range.start_bound() {
        Bound::Unbounded => Bound::Unbounded,
        Bound::Included(&col) => Bound::Included(col),
        Bound::Excluded(&col) => Bound::Excluded(col),
    };
    let end = match range.end_bound() {
        Bound::Unbounded => Bound::Unbounded,
        Bound::Included(&col) => Bound::Included(col),
        Bound::Excluded(&col) => Bound::Excluded(col),
    };
    (start, end)
}

/// The packed prefix indices of `cells` that fall in `bounds`.
fn inline_bounds(cells: &RowSlots, len: usize, bounds: &(Bound<u32>, Bound<u32>)) -> (usize, usize) {
    let slice = &cells[..len];
    let lo = match bounds.0 {
        Bound::Unbounded => 0,
        Bound::Included(col) => slice.partition_point(|slot| slot_key(slot) < col),
        Bound::Excluded(col) => slice.partition_point(|slot| slot_key(slot) <= col),
    };
    let hi = match bounds.1 {
        Bound::Unbounded => len,
        Bound::Included(col) => slice.partition_point(|slot| slot_key(slot) <= col),
        Bound::Excluded(col) => slice.partition_point(|slot| slot_key(slot) < col),
    };
    (lo.min(hi), hi.max(lo))
}

/// Borrowed columns of one row: packed slots or the heap tree, ascending by column.
enum ColsIter<'a> {
    Inline { slots: std::slice::Iter<'a, Option<(u32, Cell)>> },
    Heap(std::collections::btree_map::Range<'a, u32, Cell>),
}

impl<'a> Iterator for ColsIter<'a> {
    type Item = (&'a u32, &'a Cell);
    fn next(&mut self) -> Option<Self::Item> {
        match self {
            ColsIter::Inline { slots } => slots.by_ref().flatten().next().map(|(col, cell)| (col, cell)),
            ColsIter::Heap(range) => range.next(),
        }
    }
    fn size_hint(&self) -> (usize, Option<usize>) {
        match self {
            ColsIter::Inline { slots } => (0, Some(slots.len())),
            ColsIter::Heap(range) => range.size_hint(),
        }
    }
}

impl DoubleEndedIterator for ColsIter<'_> {
    fn next_back(&mut self) -> Option<Self::Item> {
        match self {
            ColsIter::Inline { slots } => slots.by_ref().rev().flatten().next().map(|(col, cell)| (col, cell)),
            ColsIter::Heap(range) => range.next_back(),
        }
    }
}

/// Mutable columns of one row in `range`, ascending.
enum ColsIterMut<'a> {
    Inline { slots: std::slice::IterMut<'a, Option<(u32, Cell)>> },
    Heap(std::collections::btree_map::RangeMut<'a, u32, Cell>),
}

impl<'a> Iterator for ColsIterMut<'a> {
    type Item = (&'a u32, &'a mut Cell);
    fn next(&mut self) -> Option<Self::Item> {
        match self {
            ColsIterMut::Inline { slots } => slots.by_ref().flatten().next().map(|(col, cell)| (&*col, cell)),
            ColsIterMut::Heap(range) => range.next(),
        }
    }
}

/// Owned columns of one row, ascending.
#[allow(clippy::large_enum_variant)] // the packed row's array iterator crosses this once
enum RowColsIntoIter {
    Inline(std::array::IntoIter<Option<(u32, Cell)>, ROW_INLINE>),
    Heap(std::collections::btree_map::IntoIter<u32, Cell>),
}

impl Iterator for RowColsIntoIter {
    type Item = (u32, Cell);
    fn next(&mut self) -> Option<Self::Item> {
        match self {
            RowColsIntoIter::Inline(slots) => slots.find_map(|slot| slot),
            RowColsIntoIter::Heap(map) => map.next(),
        }
    }
}

impl IntoIterator for RowCols {
    type Item = (u32, Cell);
    type IntoIter = RowColsIntoIter;
    fn into_iter(self) -> RowColsIntoIter {
        match self {
            RowCols::Inline { len: _, cells } => RowColsIntoIter::Inline(cells.into_iter()),
            RowCols::Heap(map) => RowColsIntoIter::Heap(map.into_iter()),
        }
    }
}

impl<'a> IntoIterator for &'a RowCols {
    type Item = (&'a u32, &'a Cell);
    type IntoIter = ColsIter<'a>;
    fn into_iter(self) -> ColsIter<'a> {
        self.iter()
    }
}

impl RowCols {
    /// Whether every cell of this row satisfies `f`.
    #[inline]
    fn cells_all(&self, mut f: impl FnMut(&Cell) -> bool) -> bool {
        match self {
            RowCols::Inline { len, cells } => cells[..*len as usize].iter().all(|slot| match slot {
                Some((_, cell)) => f(cell),
                None => true,
            }),
            RowCols::Heap(map) => map.values().all(f),
        }
    }
    fn new() -> Self {
        RowCols::default()
    }
    fn len(&self) -> usize {
        match self {
            RowCols::Inline { len, .. } => *len as usize,
            RowCols::Heap(map) => map.len(),
        }
    }
    fn is_empty(&self) -> bool {
        self.len() == 0
    }
    /// Demotes a small heap map back to the packed row; a large one stays a tree.
    fn from_map(map: BTreeMap<u32, Cell>) -> Self {
        if map.len() > ROW_INLINE {
            return RowCols::Heap(map);
        }
        let mut cells: RowSlots = std::array::from_fn(|_| None);
        let mut len = 0u8;
        for (col, cell) in map {
            cells[len as usize] = Some((col, cell));
            len += 1;
        }
        RowCols::Inline { len, cells }
    }
    /// Shrinks a heap tree that lost its bulk back into the inline row (hysteresis at half the
    /// inline capacity so a row hovering at the boundary does not flip on every edit).
    fn demote(&mut self) {
        if let RowCols::Heap(map) = self
            && map.len() <= ROW_INLINE / 2
        {
            let small = std::mem::take(map);
            *self = RowCols::from_map(small);
        }
    }
    fn get(&self, col: &u32) -> Option<&Cell> {
        match self {
            RowCols::Inline { len, cells } => {
                let n = *len as usize;
                let idx = cells[..n].binary_search_by_key(col, slot_key).ok()?;
                cells[idx].as_ref().map(|(_, cell)| cell)
            }
            RowCols::Heap(map) => map.get(col),
        }
    }
    fn get_mut(&mut self, col: &u32) -> Option<&mut Cell> {
        match self {
            RowCols::Inline { len, cells } => {
                let n = *len as usize;
                let idx = cells[..n].binary_search_by_key(col, slot_key).ok()?;
                cells[idx].as_mut().map(|(_, cell)| cell)
            }
            RowCols::Heap(map) => map.get_mut(col),
        }
    }
    fn contains_key(&self, col: &u32) -> bool {
        self.get(col).is_some()
    }
    fn insert(&mut self, col: u32, cell: Cell) -> Option<Cell> {
        match self {
            RowCols::Inline { len, cells } => {
                let n = *len as usize;
                let found = cells[..n].binary_search_by_key(&col, slot_key);
                if let Ok(idx) = found {
                    let slot = cells[idx].as_mut()?;
                    return Some(std::mem::replace(&mut slot.1, cell));
                }
                if n < ROW_INLINE {
                    let idx = found.err().unwrap_or(n);
                    for j in (idx..n).rev() {
                        cells.swap(j, j + 1);
                    }
                    cells[idx] = Some((col, cell));
                    *len = (n + 1) as u8;
                    return None;
                }
                let mut map = BTreeMap::new();
                for slot in cells.iter_mut() {
                    if let Some((c, value)) = slot.take() {
                        map.insert(c, value);
                    }
                }
                let old = map.insert(col, cell);
                *self = RowCols::Heap(map);
                old
            }
            RowCols::Heap(map) => map.insert(col, cell),
        }
    }
    fn remove(&mut self, col: &u32) -> Option<Cell> {
        match self {
            RowCols::Inline { len, cells } => {
                let n = *len as usize;
                let idx = cells[..n].binary_search_by_key(col, slot_key).ok()?;
                let (_, cell) = cells[idx].take()?;
                for j in idx..n.saturating_sub(1) {
                    cells.swap(j, j + 1);
                }
                if n > 0 {
                    cells[n - 1] = None;
                }
                *len = (n.saturating_sub(1)) as u8;
                Some(cell)
            }
            RowCols::Heap(map) => {
                let old = map.remove(col);
                self.demote();
                old
            }
        }
    }
    fn split_off(&mut self, col: &u32) -> Self {
        match self {
            RowCols::Inline { len, cells } => {
                let n = *len as usize;
                let idx = cells[..n].partition_point(|slot| slot_key(slot) < *col);
                let mut out: RowSlots = std::array::from_fn(|_| None);
                for (k, slot) in cells[idx..n].iter_mut().enumerate() {
                    out[k] = slot.take();
                }
                *len = idx as u8;
                RowCols::Inline { len: (n - idx) as u8, cells: out }
            }
            RowCols::Heap(map) => RowCols::from_map(map.split_off(col)),
        }
    }
    fn retain(&mut self, mut keep: impl FnMut(&u32, &mut Cell) -> bool) {
        match self {
            RowCols::Inline { len, cells } => {
                let n = *len as usize;
                let mut w = 0usize;
                for r in 0..n {
                    let kept = match cells[r].as_mut() {
                        Some((col, cell)) => keep(col, cell),
                        None => false,
                    };
                    if kept {
                        if w != r {
                            cells.swap(w, r);
                        }
                        w += 1;
                    } else {
                        cells[r] = None;
                    }
                }
                for slot in &mut cells[w..n] {
                    *slot = None;
                }
                *len = w as u8;
            }
            RowCols::Heap(map) => {
                map.retain(keep);
                self.demote();
            }
        }
    }
    fn iter(&self) -> ColsIter<'_> {
        let all: (Bound<u32>, Bound<u32>) = (Bound::Unbounded, Bound::Unbounded);
        self.range(all)
    }
    fn values(&self) -> impl Iterator<Item = &Cell> {
        self.iter().map(|(_, cell)| cell)
    }
    fn keys(&self) -> impl DoubleEndedIterator<Item = &u32> {
        self.iter().map(|(col, _)| col)
    }
    /// The smallest column this row holds. A packed row keeps its cells in the first `len` slots,
    /// so its edge is a slot read instead of a key iterator construction: `used_range` asks every
    /// row of a large sheet for its first and last column.
    fn first_col(&self) -> Option<u32> {
        match self {
            RowCols::Inline { len, cells } => {
                let n = *len as usize;
                if n == 0 { None } else { cells.first().and_then(|slot| slot.as_ref().map(|(col, _)| *col)) }
            }
            RowCols::Heap(map) => map.keys().next().copied(),
        }
    }
    /// The largest column this row holds, the other edge [`RowCols::first_col`] reads.
    fn last_col(&self) -> Option<u32> {
        match self {
            RowCols::Inline { len, cells } => {
                let n = *len as usize;
                if n == 0 { None } else { cells.get(n - 1).and_then(|slot| slot.as_ref().map(|(col, _)| *col)) }
            }
            RowCols::Heap(map) => map.keys().next_back().copied(),
        }
    }
    fn range<R: RangeBounds<u32>>(&self, range: R) -> ColsIter<'_> {
        let bounds = owned_bounds(range);
        match self {
            RowCols::Inline { len, cells } => {
                let (lo, hi) = inline_bounds(cells, *len as usize, &bounds);
                ColsIter::Inline { slots: cells[lo..hi].iter() }
            }
            RowCols::Heap(map) => ColsIter::Heap(map.range(bounds)),
        }
    }
    fn range_mut<R: RangeBounds<u32>>(&mut self, range: R) -> ColsIterMut<'_> {
        let bounds = owned_bounds(range);
        match self {
            RowCols::Inline { len, cells } => {
                let (lo, hi) = inline_bounds(cells, *len as usize, &bounds);
                ColsIterMut::Inline { slots: cells[lo..hi].iter_mut() }
            }
            RowCols::Heap(map) => ColsIterMut::Heap(map.range_mut(bounds)),
        }
    }
    /// Removes and yields (ascending by column) the cells in `range` that `pred` selects.
    fn extract_if<R: RangeBounds<u32>>(&mut self, range: R, mut pred: impl FnMut(&u32, &mut Cell) -> bool) -> std::vec::IntoIter<(u32, Cell)> {
        let bounds = owned_bounds(range);
        let mut out: Vec<(u32, Cell)> = Vec::new();
        match self {
            RowCols::Inline { len, cells } => {
                let n = *len as usize;
                let (lo, hi) = inline_bounds(cells, n, &bounds);
                let mut hits: Vec<usize> = Vec::new();
                for (i, slot) in cells.iter_mut().enumerate().take(hi).skip(lo) {
                    if let Some((col, cell)) = slot
                        && pred(col, cell)
                    {
                        hits.push(i);
                    }
                }
                if hits.is_empty() {
                    return out.into_iter();
                }
                for &i in hits.iter().rev() {
                    if let Some((col, cell)) = cells[i].take() {
                        out.push((col, cell));
                    }
                }
                out.reverse();
                let mut w = 0usize;
                for r in 0..n {
                    if cells[r].is_some() {
                        if w != r {
                            cells.swap(w, r);
                        }
                        w += 1;
                    }
                }
                for slot in &mut cells[w..n] {
                    *slot = None;
                }
                *len = w as u8;
            }
            RowCols::Heap(map) => {
                let keys: Vec<u32> = map.range(bounds).map(|(col, _)| *col).collect();
                for col in keys {
                    let matched = map.get_mut(&col).is_some_and(|cell| pred(&col, cell));
                    if matched && let Some(cell) = map.remove(&col) {
                        out.push((col, cell));
                    }
                }
                self.demote();
            }
        }
        out.into_iter()
    }
}

impl Serialize for RowCols {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(self.len()))?;
        for (col, cell) in self.iter() {
            map.serialize_entry(col, cell)?;
        }
        map.end()
    }
}

impl<'de> Deserialize<'de> for RowCols {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct RowVisitor;
        impl<'de> Visitor<'de> for RowVisitor {
            type Value = RowCols;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a map of columns to cells")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut access: A) -> Result<RowCols, A::Error> {
                let mut row = RowCols::new();
                while let Some((col, cell)) = access.next_entry::<u32, Cell>()? {
                    row.insert(col, cell);
                }
                Ok(row)
            }
        }
        deserializer.deserialize_map(RowVisitor)
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
struct Band {
    /// row → (col → cell)
    rows: BTreeMap<u32, RowCols>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct CellStore {
    bands: BTreeMap<u32, Arc<Band>>,
    len: usize,
    /// Cells holding Python code; `None` once an in-place edit could have changed one.
    #[serde(skip)]
    python: Option<usize>,
    /// Formulas that are legacy array anchors; `None` like [`CellStore::python`].
    #[serde(skip)]
    arrays: Option<usize>,
    /// Cells whose style is not the default; `None` like [`CellStore::python`].
    #[serde(skip)]
    styled: Option<usize>,
    /// Smallest and largest column holding a cell: an unset lock is unknown, `Some(None)` an
    /// empty store. A sheet built cell by cell remembers its extent and a scan remembers what it
    /// found, so `used_range` answers without walking every row again until a change may have
    /// moved or dropped an extreme.
    #[serde(skip)]
    cols: std::sync::OnceLock<Option<(u32, u32)>>,
}

impl Clone for CellStore {
    fn clone(&self) -> Self {
        let cols = std::sync::OnceLock::new();
        if let Some(extent) = self.cols.get() {
            let _ = cols.set(*extent);
        }
        CellStore { bands: self.bands.clone(), len: self.len, python: self.python, arrays: self.arrays, styled: self.styled, cols }
    }
}

/// Counts are derived state: a store compares by what it holds, not by whether it knows the counts.
impl PartialEq for CellStore {
    fn eq(&self, other: &Self) -> bool {
        self.len == other.len && self.bands == other.bands
    }
}

/// What a store's derived counts remember of one cell.
type Counts = (bool, bool, bool);

fn cell_counts(cell: &Cell) -> Counts {
    (cell.py.is_some(), cell.formula.as_ref().is_some_and(|formula| formula.array.is_some()), cell.style != crate::StyleId::DEFAULT)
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
    /// Pair slots the job's result buffer held past the pairs it produced.
    slack: usize,
    /// Touched bands that were still shared with a snapshot and copied for the undo history.
    copied: usize,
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
    report: (u32, u32),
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
                let mut slots: [Option<&mut Cell>; INLINE_WINDOW] = [const { None }; INLINE_WINDOW];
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
            if to_col != col && report.0 <= col && col <= report.1 {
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

/// Parked worker threads for the large cell-window moves and hinted formula rewrites (never on
/// wasm). A column move and a large rewrite used to spawn up to sixteen OS threads per call; on a
/// busy build host creating and joining them cost more than the bands they processed, so the
/// threads are created once (on the first large job) and wait on their own channels. Each call
/// hands one job per worker (at most the pool's threads) and waits for every job to signal
/// completion; no job borrows the caller's stack, chunks and results travel by channel.
#[cfg(not(target_arch = "wasm32"))]
mod pool {
    use std::sync::mpsc::{self, Receiver, Sender};
    use std::sync::{Mutex, OnceLock};

    type Job = Box<dyn FnOnce() + Send + 'static>;

    struct Pool {
        senders: Mutex<Vec<Sender<Job>>>,
        workers: usize,
    }

    fn pool() -> &'static Pool {
        static POOL: OnceLock<Pool> = OnceLock::new();
        POOL.get_or_init(|| {
            let want = std::thread::available_parallelism().map(std::num::NonZero::get).unwrap_or(1).min(16);
            let mut senders = Vec::with_capacity(want);
            for index in 0..want {
                let (tx, rx) = mpsc::channel::<Job>();
                if std::thread::Builder::new().name(format!("gridcraft-cells-{index}")).spawn(move || worker(rx)).is_ok() {
                    senders.push(tx);
                }
            }
            let workers = senders.len();
            Pool { senders: Mutex::new(senders), workers }
        })
    }

    fn worker(rx: Receiver<Job>) {
        while let Ok(job) = rx.recv() {
            // A panicking job must not take a parked thread down for the rest of the process; its
            // panic still reaches the hook, and the completion signal still fires.
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(job));
        }
    }

    /// The threads the pool keeps parked.
    pub(super) fn workers() -> usize {
        pool().workers
    }

    /// Runs each job on its own parked thread (any job past the pool's threads runs here) and
    /// waits until every job signalled completion or its thread went away.
    pub(super) fn run(jobs: Vec<Job>) {
        if jobs.is_empty() {
            return;
        }
        let senders: Vec<Sender<Job>> = {
            let guard = pool().senders.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.clone()
        };
        let (done_tx, done_rx) = mpsc::channel::<()>();
        let mut pending = 0usize;
        for (index, job) in jobs.into_iter().enumerate() {
            let done = done_tx.clone();
            let wrapped: Job = Box::new(move || {
                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(job));
                let _ = done.send(());
            });
            pending += 1;
            match senders.get(index) {
                Some(sender) => {
                    if let Err(mpsc::SendError(job)) = sender.send(wrapped) {
                        // The parked thread behind this channel is gone: run the job here so the
                        // work still happens (the box carries its own completion signal).
                        job();
                    }
                }
                None => wrapped(),
            }
        }
        drop(done_tx);
        for _ in 0..pending {
            if done_rx.recv().is_err() {
                break;
            }
        }
    }
}

/// A touched band taken out of the store for the window walk: its band key and shared band.
type MovedBand = (u32, Arc<Band>);

/// The most pairs a set of bands can produce: every row in them holds all the window's moved
/// columns. A dense band's worker buffer is sized to its rows instead of to the store's whole
/// cell count, so the window allocates the pairs it will hand back and no spare pages.
fn move_cols_pair_capacity(jobs: &[MovedBand], moved: &[(u32, u32)]) -> usize {
    jobs.iter().map(|(_, band)| band.rows.len()).sum::<usize>().saturating_mul(moved.len())
}

/// What one column move's window produces: the moved cell pairs, the summed stats and the
/// processed bands to put back.
type MoveColsDone = (Vec<(CellRef, CellRef)>, MoveColsStats, Vec<MovedBand>);

/// What the chunk workers of one column move share; owned so a parked pool thread can take a
/// band chunk without borrowing the caller's stack.
#[cfg(not(target_arch = "wasm32"))]
struct ColMoveSpec {
    from: u32,
    count: u32,
    to: u32,
    c0: u32,
    c1: u32,
    width: usize,
    cycles: Vec<Vec<usize>>,
    moved: Vec<(u32, u32)>,
    report: (u32, u32),
}

/// Runs one job per chunk of touched bands on the parked pool (up to sixteen workers, never on
/// wasm) and returns the pairs in band order, the summed stats and the processed bands; a small
/// store or a single chunk stays on this thread.
#[allow(clippy::too_many_arguments)]
fn move_cols_jobs(
    jobs: Vec<MovedBand>,
    from: u32,
    count: u32,
    to: u32,
    c0: u32,
    c1: u32,
    width: usize,
    cycles: &[Vec<usize>],
    moved: &[(u32, u32)],
    report: (u32, u32),
    parallel: bool,
) -> MoveColsDone {
    #[cfg(target_arch = "wasm32")]
    {
        let _ = parallel;
        record_move_cols_chunks(0);
        let mut jobs = jobs;
        let mut pairs = Vec::with_capacity(move_cols_pair_capacity(&jobs, moved));
        let mut stats = MoveColsStats::default();
        for (_, band) in jobs.iter_mut() {
            if Arc::strong_count(band) > 1 {
                stats.copied += 1;
            }
            let band = Arc::make_mut(band);
            move_band_cols(band, from, count, to, c0, c1, width, cycles, moved, report, &mut pairs, &mut stats);
        }
        stats.slack = pairs.capacity().saturating_sub(pairs.len());
        (pairs, stats, jobs)
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        let workers = if parallel { pool::workers().min(jobs.len()) } else { 1 };
        if workers <= 1 {
            let mut jobs = jobs;
            let mut pairs = Vec::with_capacity(move_cols_pair_capacity(&jobs, moved));
            let mut stats = MoveColsStats::default();
            for (_, band) in jobs.iter_mut() {
                if Arc::strong_count(band) > 1 {
                    stats.copied += 1;
                }
                let band = Arc::make_mut(band);
                move_band_cols(band, from, count, to, c0, c1, width, cycles, moved, report, &mut pairs, &mut stats);
            }
            stats.slack = pairs.capacity().saturating_sub(pairs.len());
            return (pairs, stats, jobs);
        }
        // Small contiguous chunks of bands are handed out from one shared queue instead of
        // dealt to each worker up front: a worker that wakes late or runs slower takes fewer
        // chunks while the others keep taking more, so the tail is one small chunk and the
        // available cores stay busy. Results keep their chunk index, so the pairs come out in
        // the same row-major band order as the serial walk.
        let target_chunks = (workers * 4).min(jobs.len()).max(1);
        let chunk_size = jobs.len().div_ceil(target_chunks).max(1);
        let mut chunks: Vec<(usize, Vec<MovedBand>)> = Vec::new();
        let mut rest = jobs.into_iter();
        loop {
            let chunk: Vec<MovedBand> = rest.by_ref().take(chunk_size).collect();
            if chunk.is_empty() {
                break;
            }
            chunks.push((chunks.len(), chunk));
        }
        let dispatched = chunks.len();
        record_move_cols_chunks(dispatched);
        let queue = Arc::new(std::sync::Mutex::new(chunks));
        let spec = Arc::new(ColMoveSpec { from, count, to, c0, c1, width, cycles: cycles.to_vec(), moved: moved.to_vec(), report });
        type ChunkDone = (usize, Vec<(CellRef, CellRef)>, MoveColsStats, Vec<MovedBand>);
        let (result_tx, result_rx) = std::sync::mpsc::channel::<ChunkDone>();
        let worker_jobs = workers.min(dispatched);
        let mut boxes: Vec<Box<dyn FnOnce() + Send + 'static>> = Vec::with_capacity(worker_jobs);
        for _ in 0..worker_jobs {
            let spec = Arc::clone(&spec);
            let queue = Arc::clone(&queue);
            let result_tx = result_tx.clone();
            boxes.push(Box::new(move || {
                loop {
                    let next = {
                        let mut queue = queue.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                        queue.pop()
                    };
                    let Some((index, mut chunk)) = next else { break };
                    let cap = move_cols_pair_capacity(&chunk, &spec.moved);
                    let mut pairs = Vec::with_capacity(cap);
                    let mut stats = MoveColsStats::default();
                    for (_, band) in chunk.iter_mut() {
                        if Arc::strong_count(band) > 1 {
                            stats.copied += 1;
                        }
                        let band = Arc::make_mut(band);
                        move_band_cols(
                            band,
                            spec.from,
                            spec.count,
                            spec.to,
                            spec.c0,
                            spec.c1,
                            spec.width,
                            &spec.cycles,
                            &spec.moved,
                            spec.report,
                            &mut pairs,
                            &mut stats,
                        );
                    }
                    stats.slack = pairs.capacity().saturating_sub(pairs.len());
                    let _ = result_tx.send((index, pairs, stats, chunk));
                }
            }));
        }
        drop(result_tx);
        pool::run(boxes);
        let mut results: Vec<ChunkDone> = result_rx.try_iter().collect();
        results.sort_unstable_by_key(|(index, ..)| *index);
        let total: usize = results.iter().map(|(_, part, ..)| part.len()).sum();
        let mut pairs = Vec::with_capacity(total);
        let mut stats = MoveColsStats::default();
        let mut done: Vec<(u32, Arc<Band>)> = Vec::new();
        for (_, mut part, part_stats, chunk) in results {
            pairs.append(&mut part);
            stats.fused += part_stats.fused;
            stats.in_place += part_stats.in_place;
            stats.reinserted += part_stats.reinserted;
            stats.blanks += part_stats.blanks;
            stats.slack += part_stats.slack;
            stats.copied += part_stats.copied;
            done.extend(chunk);
        }
        (pairs, stats, done)
    }
}

impl CellStore {
    pub fn new() -> Self {
        let cols = std::sync::OnceLock::new();
        let _ = cols.set(None);
        Self { python: Some(0), arrays: Some(0), styled: Some(0), cols, ..Self::default() }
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
    /// Cells using a style other than the default, when the store knows; see
    /// [`CellStore::python_cells`].
    pub fn styled_cells(&self) -> Option<usize> {
        self.styled
    }
    /// Counts the derived numbers, reusing the cached ones, and remembers them.
    fn recount(&mut self) -> (usize, usize, usize) {
        let mut counts = (0, 0, 0);
        for (_, cell) in self.iter() {
            let (py, array, styled) = cell_counts(cell);
            counts.0 += usize::from(py);
            counts.1 += usize::from(array);
            counts.2 += usize::from(styled);
        }
        self.python = Some(counts.0);
        self.arrays = Some(counts.1);
        self.styled = Some(counts.2);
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
    /// Cells using a non-default style, counting once when needed.
    pub fn count_styled_cells(&mut self) -> usize {
        match self.styled {
            Some(n) => n,
            None => self.recount().2,
        }
    }
    /// Moves the cached counts by one cell: `remove` takes its counts out, `add` puts them in.
    fn shift_counts(&mut self, counts: Option<Counts>, add: bool) {
        let Some((py, array, styled)) = counts else { return };
        let step = |known: Option<usize>| known.map(|n| if add { n + 1 } else { n.saturating_sub(1) });
        if py {
            self.python = step(self.python);
        }
        if array {
            self.arrays = step(self.arrays);
        }
        if styled {
            self.styled = step(self.styled);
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
        self.styled = None;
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
                    record_hinted_band_copy();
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
    /// band and the bands are claimed one at a time across the parked pool's workers (never on
    /// wasm), each worker probing and rewriting its own bands in parallel. The caller's `f` must
    /// be pure (results do not depend on the thread), `Send + Sync` and own the values it reads
    /// (the workers outlive the call's stack); `probe` names the one hinted cell the caller
    /// already probed and counted (its work is not counted again here). A band stays shared with a
    /// snapshot unless one of its hinted formulas changes. Returns how many hinted formulas were
    /// read and how many were replaced.
    pub(crate) fn rewrite_formulas_hinted_parallel<F>(&mut self, hints: &[CellRef], probe: Option<CellRef>, f: F) -> ParallelHintedRewrite
    where
        F: Fn(CellRef, &Formula) -> Option<Formula> + Send + Sync + 'static,
    {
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
        let jobs: Vec<BandJob> = ranges.into_iter().filter_map(|(key, range)| Some((key, range, self.bands.remove(&key)?))).collect();
        if jobs.is_empty() {
            return ParallelHintedRewrite::default();
        }
        let (rewritten, stats) = rewrite_jobs(jobs, hints, probe, f);
        record_hinted_row_lookups(stats.row_lookups);
        record_hinted_row_walks(stats.row_walks);
        record_hinted_queue_claims(stats.claims);
        for (key, band) in rewritten {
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
            // A new key widens the remembered column extent; an unknown extent stays unknown
            // until a scan (which remembers its answer).
            if let Some(extent) = self.cols.get().copied() {
                let next = match extent {
                    Some((c0, c1)) => Some((c0.min(c.col), c1.max(c.col))),
                    None => Some((c.col, c.col)),
                };
                self.cols = std::sync::OnceLock::new();
                let _ = self.cols.set(next);
            }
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
            // Dropping an extreme column leaves the remembered extent unknown until the next scan.
            if let Some(extent) = self.cols.get().copied() {
                let forget = match extent {
                    Some((c0, c1)) => c.col == c0 || c.col == c1,
                    None => true,
                };
                if forget {
                    self.cols = std::sync::OnceLock::new();
                }
            }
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
    /// For each row in `rows` (ascending and unique), whether every stored cell of that row
    /// satisfies `plain` (`true` for a row the store holds no cell in). Walks each band's row
    /// tree once in order instead of looking every row up from the band tree on its own.
    pub fn rows_all(&self, rows: &[u32], mut plain: impl FnMut(&Cell) -> bool) -> Vec<bool> {
        debug_assert!(rows.windows(2).all(|w| w[0] < w[1]), "rows are ascending and unique");
        let mut all = vec![true; rows.len()];
        let mut i = 0;
        while i < rows.len() {
            let band_key = rows[i] / BAND;
            let mut j = i + 1;
            while j < rows.len() && rows[j] / BAND == band_key {
                j += 1;
            }
            if let Some(band) = self.bands.get(&band_key) {
                let mut entries = band.rows.range(rows[i]..);
                let mut current = entries.next();
                for k in i..j {
                    let row = rows[k];
                    loop {
                        match current {
                            Some((&r, _)) if r < row => current = entries.next(),
                            Some((&r, cols)) if r == row => {
                                if !cols.cells_all(&mut plain) {
                                    all[k] = false;
                                }
                                current = entries.next();
                                break;
                            }
                            _ => break,
                        }
                    }
                }
            }
            i = j;
        }
        all
    }
    /// Smallest range containing every stored cell, `None` when empty. A store built cell by cell
    /// remembers its column extent, so a large sheet answers from it instead of walking every
    /// row; a structural change leaves the extent unknown and the walk happens once.
    pub fn used_range(&self) -> Option<RangeRef> {
        let first_band = self.bands.values().next()?;
        let last_band = self.bands.values().next_back()?;
        let r0 = *first_band.rows.keys().next()?;
        let r1 = *last_band.rows.keys().next_back()?;
        let extent = match self.cols.get().copied() {
            Some(extent) => {
                record_used_range_cached();
                extent
            }
            None => {
                record_used_range_scan();
                let mut extent: Option<(u32, u32)> = None;
                for band in self.bands.values() {
                    for cols in band.rows.values() {
                        // A packed row's edges are read without building a key iterator.
                        if let (Some(a), Some(b)) = (cols.first_col(), cols.last_col()) {
                            extent = Some(match extent {
                                Some((c0, c1)) => (c0.min(a), c1.max(b)),
                                None => (a, b),
                            });
                        }
                    }
                }
                // The scan remembers what it found; a racing check computes the same extent.
                let _ = self.cols.set(extent);
                extent
            }
        };
        let (c0, c1) = extent?;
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
        #[cfg(not(target_arch = "wasm32"))]
        if self.len >= RETAINED_PARALLEL_MIN {
            return self.retained_bytes_against_parallel(newer);
        }
        self.retained_bytes_against_serial(newer)
    }

    /// The per-band part of the undo-history charge: a cloned band's own storage and the cells,
    /// formulas and values the newer band no longer shares. Exact bytes of one band, so splitting
    /// the bands across workers sums to the same answer as one thread.
    fn retained_bytes_against_serial(&self, newer: &CellStore) -> usize {
        let mut bytes = 0usize;
        for (key, band) in &self.bands {
            let next = newer.bands.get(key);
            if next.is_some_and(|b| Arc::ptr_eq(b, band)) {
                continue;
            }
            bytes = bytes.saturating_add(retained_band_bytes(band, next.map(Arc::as_ref)));
        }
        bytes
    }

    /// [`CellStore::retained_bytes_against`] for a large store: each changed band pair travels to
    /// a parked worker (never on wasm), the workers sum their bands' bytes and the caller adds the
    /// sums; a small store or a single worker stays on this thread.
    #[cfg(not(target_arch = "wasm32"))]
    fn retained_bytes_against_parallel(&self, newer: &CellStore) -> usize {
        let pairs: Vec<(Arc<Band>, Option<Arc<Band>>)> = self
            .bands
            .iter()
            .filter_map(|(key, band)| {
                let next = newer.bands.get(key);
                if next.is_some_and(|n| Arc::ptr_eq(n, band)) {
                    return None;
                }
                Some((Arc::clone(band), next.cloned()))
            })
            .collect();
        let workers = pool::workers().min(pairs.len());
        if workers <= 1 {
            return pairs.iter().fold(0usize, |sum, (band, next)| sum.saturating_add(retained_band_bytes(band, next.as_deref())));
        }
        record_retained_charge_workers(workers);
        let chunk = pairs.len().div_ceil(workers);
        let (result_tx, result_rx) = std::sync::mpsc::channel::<usize>();
        let mut boxes: Vec<Box<dyn FnOnce() + Send + 'static>> = Vec::with_capacity(workers);
        let mut rest = pairs.into_iter();
        loop {
            let part: Vec<(Arc<Band>, Option<Arc<Band>>)> = rest.by_ref().take(chunk).collect();
            if part.is_empty() {
                break;
            }
            let result_tx = result_tx.clone();
            boxes.push(Box::new(move || {
                let bytes = part.iter().fold(0usize, |sum, (band, next)| sum.saturating_add(retained_band_bytes(band, next.as_deref())));
                let _ = result_tx.send(bytes);
            }));
        }
        drop(result_tx);
        pool::run(boxes);
        result_rx.try_iter().fold(0usize, |sum, bytes| sum.saturating_add(bytes))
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
        self.move_cols_reporting(from, count, to, 0..=u32::MAX)
    }
    /// [`CellStore::move_cols`] that reports only moved cells whose source column lies in
    /// `report`; the permutation is the same either way. The command marks only the moved block's
    /// cells as touched, so reporting the displaced columns would build pairs it discards.
    pub fn move_cols_reporting(&mut self, from: u32, count: u32, to: u32, report: std::ops::RangeInclusive<u32>) -> Vec<(CellRef, CellRef)> {
        let report = (*report.start(), *report.end());
        let end = from.saturating_add(count);
        let far = from.max(to).saturating_add(count);
        if count == 0 || from == to || far > gridcraft_core::MAX_COLS {
            return Vec::new();
        }
        // The window permutes columns; the remembered column extent is no longer known.
        self.cols = std::sync::OnceLock::new();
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
                (to_col != col && report.0 <= col && col <= report.1).then_some((col, to_col))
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
        let (pairs, stats, jobs) = move_cols_jobs(jobs, from, count, to, c0, c1, width, &cycles, &moved, report, parallel);
        for (key, band) in jobs {
            self.bands.insert(key, band);
        }
        self.len = self.len.saturating_sub(stats.blanks);
        record_move_cols_fused(stats.fused);
        record_move_cols_in_place(stats.in_place);
        record_move_cols_copied_bands(stats.copied);
        record_move_cols_reinserted(stats.reinserted);
        record_move_cols_pair_slack(stats.slack);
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
        if rows {
            // Moves whole rows (the part of each row inside the grid, as the cell walk visited)
            // from the first deleted line on: `take_rows` splits only the bands it touches, so
            // snapshots keep sharing the rest, and `put_rows` stores each row once at its new place.
            let moved = self.take_rows(first..=gridcraft_core::MAX_ROWS - 1, 0..=gridcraft_core::MAX_COLS - 1);
            self.put_rows(moved.into_iter().filter_map(|(row, cols)| Some((map(row)?, cols))));
        } else {
            // Same for columns: take every row's cells at or right of the first deleted column
            // (off-grid rows and columns included, as the cell walk took them), remap each column
            // and put the row parts back.
            let moved = self.take_rows(0..=u32::MAX, first..=u32::MAX);
            self.put_rows(moved.into_iter().map(|(row, cols)| {
                let mut out = RowCols::new();
                for (col, cell) in cols {
                    if let Some(c) = map(col) {
                        out.insert(c, cell);
                    }
                }
                (row, out)
            }));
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
    fn take_rows(&mut self, rows: RangeInclusive<u32>, cols: RangeInclusive<u32>) -> Vec<(u32, RowCols)> {
        let (r0, r1, c0, c1) = (*rows.start(), *rows.end(), *cols.start(), *cols.end());
        let mut out = Vec::new();
        if r0 > r1 || c0 > c1 {
            return out;
        }
        // Taking cells out can drop an extreme column; the remembered extent is no longer known.
        self.cols = std::sync::OnceLock::new();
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
                    let mut taken = RowCols::new();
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
    fn put_rows(&mut self, rows: impl Iterator<Item = (u32, RowCols)>) {
        // Cells landing here can widen the store's extent (or clear a blank's key).
        self.cols = std::sync::OnceLock::new();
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
fn shift_keys(cols: RowCols, delta: i64) -> RowCols {
    let mut out = RowCols::new();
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
        assert_eq!((s.python_cells(), s.array_formulas(), s.styled_cells()), (Some(0), Some(0), Some(0)));
        let python = Cell { py: Some(Arc::new(crate::PyCode::new("xl(\"A1\")"))), ..Default::default() };
        s.set(c(0, 0), python);
        let mut array = Formula::new("=A1:B1*2");
        array.array = Some(RangeRef::new(c(0, 2), c(1, 3)));
        s.set(c(1, 2), Cell { formula: Some(Arc::new(array)), ..Default::default() });
        s.set(c(2, 2), Cell::styled(Value::Number(1.0), crate::StyleId(1)));
        assert_eq!((s.python_cells(), s.array_formulas(), s.styled_cells()), (Some(1), Some(1), Some(1)));
        // The moving paths keep them: a shift takes the cells out and puts them back.
        s.shift_rows(0, 4);
        s.shift_cols(0, 1);
        assert_eq!((s.python_cells(), s.array_formulas(), s.styled_cells()), (Some(1), Some(1), Some(1)));
        // An in-place edit could have changed any; counting once remembers all.
        s.get_mut(c(4, 1)).ok_or("none")?;
        assert_eq!((s.python_cells(), s.array_formulas(), s.styled_cells()), (None, None, None));
        assert_eq!(s.count_python_cells(), 1);
        assert_eq!(s.count_array_formulas(), 1);
        assert_eq!(s.count_styled_cells(), 1);
        assert_eq!((s.python_cells(), s.array_formulas(), s.styled_cells()), (Some(1), Some(1), Some(1)));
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
        /// The cell-by-cell delete the store used before it moved whole rows: every cell from
        /// the first deleted line on is removed and stored at its mapped place.
        pub fn delete_lines(s: &mut CellStore, spans: &[(u32, u32)], rows: bool) {
            let Some(&(first, _)) = spans.first() else { return };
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
                let r = RangeRef::new(CellRef::new(first, 0), CellRef::new(MAX_ROWS - 1, MAX_COLS - 1));
                s.iter_range(r).map(|(c, _)| c).collect()
            } else {
                s.iter().filter(|(c, _)| c.col >= first).map(|(c, _)| c).collect()
            };
            let moved: Vec<(CellRef, Cell)> = keys.into_iter().filter_map(|c| s.remove(c).map(|cell| (c, cell))).collect();
            for (c, cell) in moved {
                let to = if rows { map(c.row).map(|r| CellRef::new(r, c.col)) } else { map(c.col).map(|x| CellRef::new(c.row, x)) };
                if let Some(to) = to {
                    s.set(to, cell);
                }
            }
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
        let brute = |s: &CellStore| {
            s.iter().fold(None::<RangeRef>, |acc, (at, _)| Some(acc.map_or(RangeRef::cell(at), |r| r.union(&RangeRef::cell(at)))))
        };
        assert_eq!(new.used_range(), brute(new), "{what}: used range matches a cell scan");
        assert_eq!(new.used_range(), old.used_range(), "{what}: used range");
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
    fn structured_line_deletes_match_per_cell_deletes_on_random_stores() {
        let mut rng = Lcg(0x5eed_de1e);
        for trial in 0..600 {
            let max_r = [200, 5000, MAX_ROWS][trial % 3];
            let max_c = [30, MAX_COLS][trial / 3 % 2];
            for rows in [true, false] {
                let base = random_store(&mut rng, max_r, max_c);
                let snapshot = base.clone();
                let limit = if rows { max_r } else { max_c };
                let edge = [0, 1, 63, 64, 65, 127, 128, limit.saturating_sub(2), limit.saturating_sub(1)];
                let n = 1 + rng.below(3) as usize;
                let mut starts: Vec<u32> =
                    (0..n).map(|_| if rng.below(2) == 0 { rng.pick(&edge) } else { rng.below(u64::from(limit).max(1)) as u32 }).collect();
                starts.sort_unstable();
                starts.dedup();
                let mut spans = Vec::new();
                let mut previous_end = 0u32;
                for at in starts {
                    let at = at.max(previous_end);
                    let count = 1 + rng.below(4) as u32;
                    spans.push((at, count));
                    previous_end = at.saturating_add(count).saturating_add(1 + rng.below(3) as u32);
                }
                let (mut new, mut old) = (base.clone(), base.clone());
                if rows {
                    new.delete_rows(&spans);
                } else {
                    new.delete_cols(&spans);
                }
                per_cell::delete_lines(&mut old, &spans, rows);
                let what = format!("trial {trial} rows {rows} spans {spans:?}");
                assert_same(&new, &old, &base, &snapshot, &what);
                assert_eq!(
                    (new.python_cells(), new.array_formulas(), new.styled_cells()),
                    (old.python_cells(), old.array_formulas(), old.styled_cells()),
                    "{what}: derived counts"
                );
            }
        }
    }

    #[test]
    fn line_deletes_move_whole_rows_through_take_and_put() {
        let mut s = CellStore::new();
        for row in 0..300 {
            for col in 0..4 {
                s.set(c(row, col), Cell::value(Value::Number((row * 10 + col) as f64)));
            }
        }
        reset_rows_moved();
        s.delete_rows(&[(70, 2), (180, 1)]);
        assert!(rows_taken_cells() > 0, "a row delete takes whole rows through `take_rows`");
        assert!(rows_put_cells() > 0, "and stores them once through `put_rows`");
        reset_rows_moved();
        s.delete_cols(&[(1, 1)]);
        assert!(rows_taken_cells() > 0, "a column delete takes every row's moved part through `take_rows`");
        assert!(rows_put_cells() > 0, "and puts it back through `put_rows`");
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
        assert!(move_cols_pair_slack() < 7, "the pair buffer is sized to its rows' window pairs, not the store's cells");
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
        assert_eq!(move_cols_copied_bands(), 7, "each of the seven shared touched bands is copied once for the snapshot");
        assert_eq!(move_cols_fused_rows(), 360, "each dense row gathers its window from one mutable walk");
        assert_eq!(move_cols_in_place_rows(), 360);
        assert_eq!(move_cols_reinserted_cells(), 1, "only the sparse row's window cell goes back through the tree");
        assert!(move_cols_pair_slack() < 7, "each worker's pair buffer is sized to the rows of its bands, not the store's cells");
        assert_eq!(pairs.len(), 360 * 7 + 1);
        assert!(pairs.windows(2).all(|w| w[0] < w[1]), "chunks claimed from the queue come back in row-major band order");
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

    #[test]
    fn row_cols_pack_small_rows_and_spill_wide_ones() -> Result<(), Box<dyn std::error::Error>> {
        let mut row = RowCols::new();
        for col in 0..10u32 {
            assert!(row.insert(col, Cell::value(f64::from(col).into())).is_none());
        }
        assert!(matches!(row, RowCols::Inline { len: 10, .. }), "a ten-column row stays packed inline");
        assert_eq!(row.len(), 10);
        assert_eq!(row.get(&4).and_then(|cell| cell.value.as_f64()), Some(4.0));
        assert!(row.contains_key(&9) && !row.contains_key(&10));
        assert_eq!(row.range(2..=4).map(|(col, _)| *col).collect::<Vec<_>>(), [2, 3, 4]);
        assert_eq!(row.range(2..).map(|(col, _)| *col).collect::<Vec<_>>(), [2, 3, 4, 5, 6, 7, 8, 9]);
        assert_eq!(row.range(..3).map(|(col, _)| *col).collect::<Vec<_>>(), [0, 1, 2]);
        assert_eq!(row.keys().next_back(), Some(&9));
        for (_, cell) in row.range_mut(3..=5) {
            cell.value = Value::Number(99.0);
        }
        assert_eq!(row.get(&4).and_then(|cell| cell.value.as_f64()), Some(99.0));
        for col in 10..20u32 {
            assert!(row.insert(col, Cell::value(f64::from(col).into())).is_none());
        }
        assert!(matches!(row, RowCols::Heap(_)), "a twenty-column row spills to a map");
        assert_eq!(row.len(), 20);
        Ok(())
    }

    #[test]
    fn row_cols_split_extract_and_retain_keep_columns_in_order() -> Result<(), Box<dyn std::error::Error>> {
        let mut row = RowCols::new();
        for col in 0..17u32 {
            row.insert(col, Cell::value(f64::from(col).into()));
        }
        let split = row.split_off(&14);
        assert_eq!(split.keys().copied().collect::<Vec<_>>(), [14, 15, 16]);
        assert_eq!(row.len(), 14);
        let taken: Vec<(u32, Cell)> = row.extract_if(2..=4, |col, _| *col != 3).collect();
        assert_eq!(taken.iter().map(|(col, _)| *col).collect::<Vec<_>>(), [2, 4]);
        assert_eq!(row.range(1..=5).map(|(col, _)| *col).collect::<Vec<_>>(), [1, 3, 5]);
        row.retain(|col, _| *col % 2 == 0);
        assert_eq!(row.keys().copied().collect::<Vec<_>>(), [0, 6, 8, 10, 12]);
        assert!(matches!(row, RowCols::Inline { len: 5, .. }), "a shrunk row packs back inline");
        Ok(())
    }

    #[test]
    fn row_edges_match_the_iterated_keys_across_forms_and_mutations() {
        let edges = |row: &RowCols| (row.first_col(), row.last_col());
        let iterated = |row: &RowCols| (row.keys().next().copied(), row.keys().next_back().copied());
        let mut row = RowCols::new();
        assert_eq!(edges(&row), (None, None));
        for col in [2u32, 5, 9, 14, 1] {
            row.insert(col, Cell::value(f64::from(col).into()));
            assert_eq!(edges(&row), iterated(&row), "after inserting column {col}");
        }
        // Ten columns stay packed inline; the eleventh spills to the map.
        let mut inline = RowCols::new();
        for col in 0..10u32 {
            inline.insert(col, Cell::value(f64::from(col).into()));
        }
        assert!(matches!(inline, RowCols::Inline { .. }), "ten columns stay packed inline");
        assert_eq!(edges(&inline), (Some(0), Some(9)));
        inline.remove(&0);
        inline.insert(10, Cell::value(1.0.into()));
        assert!(matches!(inline, RowCols::Inline { .. }), "ten columns after removing the first stay inline");
        assert_eq!(edges(&inline), iterated(&inline), "after removing the first and appending");
        let mut heap = inline.clone();
        for col in 11..17u32 {
            heap.insert(col, Cell::value(f64::from(col).into()));
        }
        assert!(matches!(heap, RowCols::Heap(_)), "past ten columns the row spills to a tree");
        assert_eq!(edges(&heap), (Some(1), Some(16)));
        assert_eq!(edges(&heap), iterated(&heap));
        let rest = heap.split_off(&9);
        assert_eq!(edges(&heap), iterated(&heap), "the left side of a split");
        assert_eq!(edges(&rest), iterated(&rest), "the right side of a split");
        heap.retain(|col, _| *col % 2 == 0);
        assert_eq!(edges(&heap), iterated(&heap), "after retain");
        let mut row = RowCols::new();
        for col in [3u32, 7, 11, 15] {
            row.insert(col, Cell::value(f64::from(col).into()));
        }
        let taken: Vec<u32> = row.extract_if(..=10, |_, _| true).map(|(col, _)| col).collect();
        assert_eq!(taken, vec![3, 7]);
        assert_eq!(edges(&row), (Some(11), Some(15)));
        assert_eq!(edges(&row), iterated(&row), "after extracting a prefix");
    }

    #[test]
    fn used_range_tracks_the_extreme_columns_of_packed_and_heap_rows() {
        let brute = |s: &CellStore| {
            s.iter().fold(None::<RangeRef>, |acc, (at, _)| Some(acc.map_or(RangeRef::cell(at), |r| r.union(&RangeRef::cell(at)))))
        };
        let mut s = CellStore::new();
        s.set(c(0, 3), Cell::value(1.0.into()));
        s.set(c(70, 12), Cell::value(2.0.into()));
        for col in 0..15u32 {
            s.set(c(130, col), Cell::value(f64::from(col).into()));
        }
        reset_used_range_counters();
        assert_eq!(s.used_range().map(|r| r.a1()).as_deref(), Some("A1:O131"));
        assert_eq!((used_range_scans(), used_range_cached()), (0, 1), "a store built cell by cell remembers its column extent");
        assert_eq!(s.used_range(), brute(&s));
        // A column move, a row delete and a column delete keep the extrema equal to a cell scan
        // and leave the remembered extent to the next scan.
        reset_used_range_counters();
        s.move_cols(3, 2, 10);
        assert_eq!(s.used_range(), brute(&s));
        assert_eq!(used_range_scans(), 1, "a column move walks the rows on the next check");
        reset_used_range_counters();
        s.delete_rows(&[(0, 1)]);
        assert_eq!(s.used_range(), brute(&s));
        reset_used_range_counters();
        s.delete_cols(&[(0, 4)]);
        assert_eq!(s.used_range(), brute(&s));
        assert_eq!(used_range_scans(), 1, "a deleted column line leaves the extent to the next scan");
    }

    #[test]
    fn used_range_remembers_its_extent_until_an_extreme_changes() {
        let brute = |s: &CellStore| {
            s.iter().fold(None::<RangeRef>, |acc, (at, _)| Some(acc.map_or(RangeRef::cell(at), |r| r.union(&RangeRef::cell(at)))))
        };
        let mut s = CellStore::new();
        s.set(c(0, 2), Cell::value(1.0.into()));
        s.set(c(5, 7), Cell::value(2.0.into()));
        reset_used_range_counters();
        assert_eq!(s.used_range().map(|r| r.a1()).as_deref(), Some("C1:H6"));
        assert_eq!((used_range_scans(), used_range_cached()), (0, 1), "a store built by set answers from the extent");
        // An interior key coming and going leaves the remembered extent exact.
        s.set(c(3, 4), Cell::value(3.0.into()));
        s.remove(c(3, 4));
        reset_used_range_counters();
        assert_eq!(s.used_range(), brute(&s));
        assert_eq!((used_range_scans(), used_range_cached()), (0, 1), "an interior removal keeps the extent");
        // Dropping an extreme column leaves the extent unknown; the next check walks the rows
        // once and remembers what it found.
        s.remove(c(0, 2));
        reset_used_range_counters();
        assert_eq!(s.used_range().map(|r| r.a1()).as_deref(), Some("H6"));
        assert_eq!((used_range_scans(), used_range_cached()), (1, 0));
        assert_eq!(s.used_range().map(|r| r.a1()).as_deref(), Some("H6"));
        assert_eq!((used_range_scans(), used_range_cached()), (1, 1), "the scan's answer is remembered");
        // A set on a remembered store widens it; on an unknown one it stays unknown.
        s.set(c(0, 0), Cell::value(4.0.into()));
        reset_used_range_counters();
        assert_eq!(s.used_range(), brute(&s));
        assert_eq!((used_range_scans(), used_range_cached()), (0, 1), "the gauge grew with the new column");
        // A store read from a file has no remembered extent until a check scans it.
        let mut back: CellStore = serde_json::from_value(serde_json::to_value(&s).expect("json")).expect("a store");
        assert_eq!(back, s);
        reset_used_range_counters();
        assert_eq!(back.used_range(), brute(&s));
        assert_eq!(used_range_scans(), 1, "a deserialized store answers the first check with a scan");
        assert_eq!(back.used_range(), brute(&s));
        assert_eq!((used_range_scans(), used_range_cached()), (1, 1));
        // `shift_rows` keeps the columns of every cell, but its rows can leave the grid, so the
        // extent is asked again rather than trusted.
        back.shift_rows(0, 1);
        reset_used_range_counters();
        assert_eq!(back.used_range(), brute(&back));
        assert_eq!(used_range_scans(), 1);
    }

    #[test]
    fn rows_all_walks_bands_and_packed_or_heap_rows() {
        let mut s = CellStore::new();
        for row in [0u32, 2, 63, 64, 65, 129] {
            for col in 0..10u32 {
                s.set(c(row, col), Cell::value(f64::from(col).into()));
            }
        }
        // A wide (heap) row that spills its map.
        for col in 10..20u32 {
            s.set(c(64, col), Cell::value(f64::from(col).into()));
        }
        let rows = [0u32, 1, 2, 63, 64, 65, 127, 129, 200];
        let flags = s.rows_all(&rows, |cell| cell.style == crate::StyleId::DEFAULT);
        assert_eq!(flags, vec![true, true, true, true, true, true, true, true, true], "missing rows answer plain");
        assert_eq!(
            s.rows_all(&rows, |_| false),
            vec![false, true, false, false, false, false, true, false, true],
            "rows with cells answer not plain and rows the store does not hold answer plain"
        );
        // A non-plain cell on one row marks only that row.
        let styled = crate::StyleId(1);
        s.set(c(64, 15), Cell::styled(15.0.into(), styled));
        let flags = s.rows_all(&rows, |cell| cell.style == crate::StyleId::DEFAULT);
        assert_eq!(flags, vec![true, true, true, true, false, true, true, true, true]);
    }

    #[test]
    fn move_cols_reporting_narrows_the_pairs_not_the_permutation() {
        for sparse in [false, true] {
            let mut base = CellStore::new();
            for row in 0..260u32 {
                for col in 0..12u32 {
                    if sparse && row % 2 == 0 && col == 3 {
                        continue;
                    }
                    base.set(c(row, col), Cell::value(f64::from(col + row * 12).into()));
                }
            }
            let mut all = base.clone();
            let mut narrow = base.clone();
            let all_pairs = all.move_cols(1, 2, 6);
            let narrow_pairs = narrow.move_cols_reporting(1, 2, 6, 1..=2);
            for (row, col) in (0..260u32).flat_map(|r| (0..12u32).map(move |c| (r, c))) {
                assert_eq!(
                    all.get(c(row, col)).map(|x| x.value.clone()),
                    narrow.get(c(row, col)).map(|x| x.value.clone()),
                    "sparse {sparse}: {row}:{col}"
                );
            }
            assert!(!narrow_pairs.is_empty(), "sparse {sparse}: the reported block moves");
            assert!(narrow_pairs.len() < all_pairs.len(), "sparse {sparse}: only the block's moved cells are reported");
            for (from, to) in &narrow_pairs {
                assert!((1..=2).contains(&from.col) && all_pairs.contains(&(*from, *to)), "sparse {sparse}: {from:?} -> {to:?}");
            }
        }
    }

    #[test]
    fn row_cols_forms_compare_and_serialize_alike() -> Result<(), serde_json::Error> {
        let mut inline = RowCols::new();
        let mut heap = RowCols::new();
        for col in 0..10u32 {
            inline.insert(col, Cell::value(f64::from(col).into()));
        }
        for col in 0..15u32 {
            heap.insert(col, Cell::value(f64::from(col).into()));
        }
        for col in 10..15u32 {
            heap.remove(&col);
        }
        assert!(matches!(heap, RowCols::Heap(_)), "ten columns after spilling stay a map");
        assert_eq!(inline, heap);
        assert_eq!(serde_json::to_value(&inline)?, serde_json::to_value(&heap)?);
        let back: RowCols = serde_json::from_value(serde_json::to_value(&inline)?)?;
        assert_eq!(back, inline);
        Ok(())
    }

    /// A band still shared with a snapshot is copied once when a hinted formula in it changes;
    /// the snapshot keeps its old formula and the working store gets the new one.
    #[test]
    fn a_shared_hinted_band_copies_once_and_the_snapshot_keeps_its_formula() -> Result<(), Box<dyn std::error::Error>> {
        let mut s = CellStore::new();
        s.set(c(0, 0), Cell { formula: Some(Arc::new(crate::Formula::new("=A1*2"))), ..Default::default() });
        let snapshot = s.clone();
        let hints = [c(0, 0)];
        reset_hinted_band_copies();
        let stats = s.rewrite_formulas_hinted_parallel(&hints, None, |_, _| Some(crate::Formula::new("=B1*2")));
        assert_eq!(stats.replaced, 1);
        assert_eq!(hinted_band_copies(), 1, "one shared band copied once for its changed formula");
        let text = |store: &CellStore| -> String {
            store.get(c(0, 0)).and_then(|cell| cell.formula.as_ref()).map(|f| f.text.to_string()).unwrap_or_default()
        };
        assert_eq!(text(&s), "B1*2");
        assert_eq!(text(&snapshot), "A1*2", "the snapshot's band is untouched");
        Ok(())
    }

    /// The undo-history charge walks the old store's cells against the newer row by column:
    /// a changed formula pays its container, text and one tree node each, while a shared text
    /// allocation or a formula Arc the newer snapshot still holds is not charged again.
    #[test]
    fn retained_bytes_charges_a_changed_formula_tree_and_spares_shared_arcs() -> Result<(), Box<dyn std::error::Error>> {
        use std::mem::size_of;
        let formula = |text: &str| Cell { formula: Some(Arc::new(crate::Formula::new(text))), ..Default::default() };
        let mut s = CellStore::new();
        s.set(c(0, 0), formula("=A1*2"));
        s.set(c(0, 1), Cell::value(Value::text("shared")));
        s.set(c(0, 2), formula("=1+1"));
        let old = s.clone();
        let changed = Arc::new(crate::Formula::new("=B1*2"));
        s.update(c(0, 0), |cell| cell.formula = Some(changed));
        // The newer row has its cells in other columns too: the merge walk still pairs by column.
        s.set(c(1, 0), Cell::value(Value::Number(7.0)));
        let bytes = old.retained_bytes_against(&s);
        let band = size_of::<Band>();
        let row = size_of::<u32>() + 3 * size_of::<usize>();
        let cell = size_of::<u32>() + size_of::<Cell>() + 3 * size_of::<usize>();
        let old_formula = old.get(c(0, 0)).and_then(|cell| cell.formula.as_ref()).ok_or("formula")?;
        let nodes = old_formula.with_expr(gridcraft_formula::Expr::node_count).unwrap_or(0);
        let formula_bytes = size_of::<crate::Formula>() + old_formula.text.len() + nodes * size_of::<gridcraft_formula::Expr>();
        assert_eq!(bytes, band + row + 3 * cell + formula_bytes, "only the changed formula's own tree is charged");
        assert_eq!(s.retained_bytes_against(&s), 0, "a store against itself retains nothing new");
        Ok(())
    }

    /// A large undo-history charge splits its bands across the parked workers and sums to the
    /// exact bytes a single-threaded walk charges; a small store stays on the caller's thread.
    #[test]
    fn a_large_history_charge_runs_its_bands_on_workers_and_sums_the_same_bytes() -> Result<(), Box<dyn std::error::Error>> {
        let mut s = CellStore::new();
        for row in 0..500u32 {
            for col in 0..10u32 {
                let cell = if col % 2 == 0 {
                    Cell::value(Value::Number(f64::from(row * 10 + col)))
                } else {
                    Cell { formula: Some(Arc::new(crate::Formula::new(&format!("=A{}*2", row + 1)))), ..Default::default() }
                };
                s.set(c(row, col), cell);
            }
        }
        let old = s.clone();
        let mut next = s.clone();
        for row in 0..500u32 {
            next.update(c(row, 1), |cell| cell.formula = Some(Arc::new(crate::Formula::new(&format!("=A{}+1", row + 1)))));
        }
        crate::store::reset_retained_charge_workers();
        let parallel = old.retained_bytes_against(&next);
        assert!(crate::store::retained_charge_workers() > 1, "a 5000-cell charge splits its bands across the parked workers");
        let serial = old.retained_bytes_against_serial(&next);
        assert_eq!(parallel, serial, "the workers sum to the bytes one thread charges");
        assert!(parallel > 500 * 10 * std::mem::size_of::<Cell>(), "the duplicated cells and changed formulas are charged");

        // A small store never wakes the pool.
        let mut small = CellStore::new();
        small.set(c(0, 0), Cell::value(Value::Number(1.0)));
        let old_small = small.clone();
        small.set(c(0, 1), Cell::value(Value::Number(2.0)));
        crate::store::reset_retained_charge_workers();
        assert!(old_small.retained_bytes_against(&small) > 0);
        assert_eq!(crate::store::retained_charge_workers(), 0, "a small charge stays on this thread");
        Ok(())
    }

    #[test]
    fn a_column_move_keeps_ten_column_rows_packed_inline() -> Result<(), Box<dyn std::error::Error>> {
        let mut s = CellStore::new();
        for row in 0..8u32 {
            for col in 0..10u32 {
                s.set(c(row, col), Cell::value(Value::Number(f64::from(row * 10 + col))));
            }
        }
        let original = s.bands.get(&0).ok_or("band 0")?;
        for row in original.rows.values() {
            assert!(matches!(row, RowCols::Inline { len: 10, .. }), "a ten-column row packs inline");
        }
        let snap = s.clone();
        reset_move_cols_counters();
        let pairs = s.move_cols(1, 2, 6);
        assert_eq!(pairs.len(), 8 * 7);
        assert_eq!(move_cols_copied_bands(), 1, "the shared band is copied once for the snapshot");
        let moved = s.bands.get(&0).ok_or("band 0")?;
        for row in moved.rows.values() {
            assert!(matches!(row, RowCols::Inline { len: 10, .. }), "the moved row is still one packed row");
        }
        assert!(!Arc::ptr_eq(snap.bands.get(&0).ok_or("band 0")?, moved), "the snapshot keeps its own band");
        assert_eq!(snap.get(c(0, 1)).and_then(|cell| cell.value.as_f64()), Some(1.0));
        assert_eq!(s.get(c(0, 6)).and_then(|cell| cell.value.as_f64()), Some(1.0));
        Ok(())
    }
}
