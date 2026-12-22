use super::RangeRef;
use crate::eval::Area;
use gridcraft_core::{CellRef, MAX_COLS, MAX_ROWS};
use gridcraft_formula::adjust::{Axis, map_index, map_span};
use std::collections::BTreeSet;
use std::hash::{BuildHasherDefault, Hasher};
use std::ops::{Deref, DerefMut};
use std::sync::Arc;

/// A fast, non-cryptographic hasher for cell keys (FxHash-style multiply-rotate).
#[derive(Default, Clone, Copy)]
pub struct FxHasher(u64);

impl Hasher for FxHasher {
    #[inline(always)]
    fn finish(&self) -> u64 {
        self.0
    }
    #[inline(always)]
    fn write(&mut self, bytes: &[u8]) {
        for b in bytes {
            self.write_u64(*b as u64);
        }
    }
    #[inline(always)]
    fn write_u64(&mut self, i: u64) {
        self.0 = (self.0.rotate_left(5) ^ i).wrapping_mul(0x51_7c_c1_b7_27_22_0a_95);
    }
    #[inline(always)]
    fn write_u32(&mut self, i: u32) {
        self.write_u64(i as u64);
    }
    #[inline(always)]
    fn write_usize(&mut self, i: usize) {
        self.write_u64(i as u64);
    }
}

pub(super) type HashMap<K, V> = std::collections::HashMap<K, V, BuildHasherDefault<FxHasher>>;

pub(super) type HashSet<K> = std::collections::HashSet<K, BuildHasherDefault<FxHasher>>;

pub type Key = (usize, CellRef);

// Entries of the single-cell precedent index a range query visited, so a test can hold that a
// narrow plan reads only its columns instead of scanning the index.
#[cfg(test)]
thread_local! {
    static RANGE_ENTRIES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static PLAN_ROWS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static PLAN_DIRECT_ROWS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static CELL_ROWS_MAPPED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static REMAP_SETS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static INLINE_AREA_MAPS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static INLINE_DEP_MAPS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static HEAP_DEP_MAPS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static BLOCK_NODE_DIRECT_INSERTS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static BLOCK_DEP_MAPS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static INLINE_ROW_COLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static BLOCK_ROW_ROTATIONS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static ROW_LINE_ROWS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static ROW_LINE_DEP_MAPS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
static BLOCK_PATCH_PARALLEL_CHUNKS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Counts the row chunks a large column move patched across workers (0 when the patch ran on the
/// calling thread). Test-only.
#[cfg(test)]
pub(super) fn take_block_patch_parallel_chunks() -> usize {
    BLOCK_PATCH_PARALLEL_CHUNKS.swap(0, std::sync::atomic::Ordering::Relaxed)
}

#[cfg(test)]
pub(super) fn take_range_entries() -> usize {
    RANGE_ENTRIES.with(|entries| entries.replace(0))
}

/// Counts the formula-node rows a column-move plan walks in row order: the plan names its
/// formulas directly from the node index instead of collecting dependents and sorting them.
#[cfg(test)]
pub(super) fn take_plan_rows() -> usize {
    PLAN_ROWS.with(|rows| rows.replace(0))
}

#[cfg(test)]
pub(super) fn note_plan_row() {
    PLAN_ROWS.with(|rows| rows.set(rows.get() + 1));
}

#[cfg(not(test))]
#[inline(always)]
pub(super) fn note_plan_row() {}

/// Counts the formula-node rows the column-move plan walked in place through the chunked row
/// table (without building a row list first). Test-only.
#[cfg(test)]
pub(super) fn take_plan_direct_rows() -> usize {
    PLAN_DIRECT_ROWS.with(|rows| rows.replace(0))
}

fn note_entry() {
    #[cfg(test)]
    RANGE_ENTRIES.with(|entries| entries.set(entries.get() + 1));
}

/// Counts the precedent rows `restructure` maps one by one and re-inserts into a rebuilt row map:
/// a column move and a column line edit carry each column's row map whole instead.
#[cfg(test)]
pub(super) fn take_cell_rows_mapped() -> usize {
    CELL_ROWS_MAPPED.with(|rows| rows.replace(0))
}

#[cfg(test)]
fn note_cell_row() {
    CELL_ROWS_MAPPED.with(|rows| rows.set(rows.get() + 1));
}

/// Counts the dependent sets the generic `remap_set` walks: a column move's block permutation
/// remaps its sets through a specialised pass instead.
#[cfg(test)]
pub(super) fn take_remap_sets() -> usize {
    REMAP_SETS.with(|calls| calls.replace(0))
}

#[cfg(test)]
fn note_remap_set() {
    REMAP_SETS.with(|calls| calls.set(calls.get() + 1));
}

/// Counts the moved nodes whose precedent areas were mapped in the node itself (no allocation
/// walk): a column move keeps the first two areas inline.
#[cfg(test)]
pub(super) fn take_inline_area_maps() -> usize {
    INLINE_AREA_MAPS.with(|maps| maps.replace(0))
}

#[cfg(test)]
fn note_inline_area_map() {
    INLINE_AREA_MAPS.with(|maps| maps.set(maps.get() + 1));
}

/// Counts the dependent rows a block column move remapped in place (one or two keys inline) and
/// the rows that kept the larger set walk.
#[cfg(test)]
pub(super) fn take_inline_dep_maps() -> usize {
    INLINE_DEP_MAPS.with(|maps| maps.replace(0))
}

#[cfg(test)]
pub(super) fn take_heap_dep_maps() -> usize {
    HEAP_DEP_MAPS.with(|maps| maps.replace(0))
}

#[cfg(test)]
fn note_inline_dep_map() {
    INLINE_DEP_MAPS.with(|maps| maps.set(maps.get() + 1));
}

#[cfg(test)]
fn note_heap_dep_map() {
    HEAP_DEP_MAPS.with(|maps| maps.set(maps.get() + 1));
}

/// Counts the moved nodes a block column move stores straight into the node map from its
/// extraction (no staging list of remapped nodes). Test-only.
#[cfg(test)]
pub(super) fn take_block_node_direct_inserts() -> usize {
    BLOCK_NODE_DIRECT_INSERTS.with(|n| n.replace(0))
}

/// Counts the precedent column row maps a block column move remaps in one contiguous walk over
/// the column's rows. Test-only: the old per-row loop over a tree map never incremented it.
#[cfg(test)]
pub(super) fn take_block_dep_maps() -> usize {
    BLOCK_DEP_MAPS.with(|maps| maps.replace(0))
}

#[cfg(test)]
fn note_block_node_direct_insert() {
    BLOCK_NODE_DIRECT_INSERTS.with(|n| n.set(n.get() + 1));
}

/// Counts the edited sheet's formula rows a block column move patched while the row's columns
/// still lived inline in the node map (no per-row heap list) and the rows whose window was rotated
/// into its new column order instead of sorting the row's whole list.
#[cfg(test)]
pub(super) fn take_inline_row_cols() -> usize {
    INLINE_ROW_COLS.with(|rows| rows.replace(0))
}

#[cfg(test)]
pub(super) fn take_block_row_rotations() -> usize {
    BLOCK_ROW_ROTATIONS.with(|rows| rows.replace(0))
}

#[cfg(test)]
fn note_inline_row_cols() {
    INLINE_ROW_COLS.with(|rows| rows.set(rows.get() + 1));
}

#[cfg(test)]
fn note_block_row_rotation() {
    BLOCK_ROW_ROTATIONS.with(|rows| rows.set(rows.get() + 1));
}

/// Counts the edited sheet's formula rows a row line edit moved whole to their mapped row in the
/// chunked node table (instead of taking every node out and inserting it again). Test-only: the
/// old per-node path never incremented it.
#[cfg(test)]
pub(super) fn take_row_line_rows() -> usize {
    ROW_LINE_ROWS.with(|rows| rows.replace(0))
}

#[cfg(test)]
fn note_row_line_row() {
    ROW_LINE_ROWS.with(|rows| rows.set(rows.get() + 1));
}

/// Counts the precedent column row maps a row line edit shifted in place block by block (instead
/// of rebuilding the column's map row by row). Test-only.
#[cfg(test)]
pub(super) fn take_row_line_dep_maps() -> usize {
    ROW_LINE_DEP_MAPS.with(|maps| maps.replace(0))
}

#[cfg(test)]
fn note_row_line_dep_map() {
    ROW_LINE_DEP_MAPS.with(|maps| maps.set(maps.get() + 1));
}

/// Precedent areas a formula usually keeps in hand: most formulas read one or two cells or ranges,
/// so the first two areas live in the node itself instead of an allocation the graph walk chases
/// across memory every structural edit. Separate one- and two-area variants keep the inline node
/// at 48 bytes of payload (the enum tag and the dynamic-formula bit share the variants) instead of
/// an inline array with a length byte, which made every row entry a third larger.
#[derive(Clone, Debug, Default)]
pub(super) enum Areas {
    #[default]
    Empty,
    One(Area),
    Two([Area; 2]),
    Many(Vec<Area>),
    DynEmpty,
    DynOne(Area),
    DynTwo([Area; 2]),
    DynMany(Vec<Area>),
}

impl From<Vec<Area>> for Areas {
    fn from(mut areas: Vec<Area>) -> Self {
        match areas.len() {
            0 => Areas::Empty,
            1 => Areas::One(areas.remove(0)),
            2 => Areas::Two([areas[0], areas[1]]),
            _ => Areas::Many(areas),
        }
    }
}

impl Deref for Areas {
    type Target = [Area];
    fn deref(&self) -> &[Area] {
        match self {
            Areas::Empty | Areas::DynEmpty => &[],
            Areas::One(area) | Areas::DynOne(area) => std::slice::from_ref(area),
            Areas::Two(items) | Areas::DynTwo(items) => items,
            Areas::Many(areas) | Areas::DynMany(areas) => areas,
        }
    }
}

impl DerefMut for Areas {
    fn deref_mut(&mut self) -> &mut [Area] {
        match self {
            Areas::Empty | Areas::DynEmpty => &mut [],
            Areas::One(area) | Areas::DynOne(area) => std::slice::from_mut(area),
            Areas::Two(items) | Areas::DynTwo(items) => items,
            Areas::Many(areas) | Areas::DynMany(areas) => areas,
        }
    }
}

impl Areas {
    #[cfg(test)]
    pub(super) fn is_inline(&self) -> bool {
        !matches!(self, Areas::Many(_) | Areas::DynMany(_))
    }

    #[inline]
    pub(super) fn is_dynamic(&self) -> bool {
        matches!(self, Areas::DynEmpty | Areas::DynOne(_) | Areas::DynTwo(_) | Areas::DynMany(_))
    }

    #[inline]
    pub(super) fn set_dynamic(&mut self, on: bool) {
        if self.is_dynamic() == on {
            return;
        }
        let old = std::mem::replace(self, Areas::Empty);
        *self = match old {
            Areas::Empty => Areas::DynEmpty,
            Areas::One(area) => Areas::DynOne(area),
            Areas::Two(items) => Areas::DynTwo(items),
            Areas::Many(areas) => Areas::DynMany(areas),
            Areas::DynEmpty => Areas::Empty,
            Areas::DynOne(area) => Areas::One(area),
            Areas::DynTwo(items) => Areas::Two(items),
            Areas::DynMany(areas) => Areas::Many(areas),
        };
    }

    pub(super) fn retain_mut(&mut self, mut f: impl FnMut(&mut Area) -> bool) {
        let dynamic = self.is_dynamic();
        match self {
            Areas::Empty | Areas::DynEmpty => {}
            Areas::One(area) | Areas::DynOne(area) => {
                if !f(area) {
                    *self = if dynamic { Areas::DynEmpty } else { Areas::Empty };
                }
            }
            Areas::Two(items) | Areas::DynTwo(items) => {
                let keep_first = f(&mut items[0]);
                let keep_second = f(&mut items[1]);
                *self = match (keep_first, keep_second, dynamic) {
                    (true, true, false) => Areas::Two(*items),
                    (true, true, true) => Areas::DynTwo(*items),
                    (true, false, false) => Areas::One(items[0]),
                    (true, false, true) => Areas::DynOne(items[0]),
                    (false, true, false) => Areas::One(items[1]),
                    (false, true, true) => Areas::DynOne(items[1]),
                    (false, false, false) => Areas::Empty,
                    (false, false, true) => Areas::DynEmpty,
                };
            }
            Areas::Many(areas) | Areas::DynMany(areas) => areas.retain_mut(f),
        }
    }
}

/// A block column move as its hot loops read it: `count` columns at `from` laid down at `to`,
/// with the window (`lo..far`) and the block's end precomputed once, and the column and area
/// mapping inline so a graph patch does not pay a call per column, key or area.
#[derive(Clone, Copy)]
struct Block {
    from: u32,
    count: u32,
    to: u32,
    end: u32,
    lo: u32,
    far: u32,
}

impl Block {
    #[inline(always)]
    fn new(from: u32, count: u32, to: u32) -> Self {
        let end = from.saturating_add(count);
        let lo = from.min(to);
        let far = from.max(to).saturating_add(count);
        Block { from, count, to, end, lo, far }
    }

    /// Where column `v` inside the window (`lo..far`) lands under the block's permutation.
    #[inline(always)]
    fn col_mapped(&self, v: u32) -> u32 {
        if v >= self.from && v < self.end {
            self.to + (v - self.from)
        } else if self.to > self.from {
            v - self.count
        } else {
            v + self.count
        }
    }

    /// Where column `v` lands under the block's permutation.
    #[inline(always)]
    fn col(&self, v: u32) -> u32 {
        if v < self.lo || v >= self.far { v } else { self.col_mapped(v) }
    }

    /// Where a column span lands; `None` when it crosses a boundary between the block, the
    /// displaced columns and the outside, so the formula is resolved from the workbook again.
    #[inline(always)]
    fn span(&self, lo: u32, hi: u32) -> Option<(u32, u32)> {
        if lo >= self.from && hi < self.end {
            Some((self.to + (lo - self.from), self.to + (hi - self.from)))
        } else if self.to > self.from && lo >= self.end && hi < self.to + self.count {
            Some((lo - self.count, hi - self.count))
        } else if self.to < self.from && hi < self.from && lo >= self.to {
            Some((lo + self.count, hi + self.count))
        } else if hi < self.lo || lo >= self.far {
            Some((lo, hi))
        } else {
            None
        }
    }

    /// [`map_area_block`] with the window precomputed and inlined; `mapped` holds the new column
    /// of every column in the window, indexed by `col - lo`.
    #[inline(always)]
    fn area(&self, area: Area, edited: usize, mapped: &[u32]) -> Option<Area> {
        if area.sheet != edited {
            return Some(area);
        }
        let range = area.range;
        if range.end.col < self.lo || range.start.col >= self.far {
            return Some(area);
        }
        if range.start.col == range.end.col {
            let col = mapped[(range.start.col - self.lo) as usize];
            return Some(Area { sheet: edited, range: RangeRef { start: CellRef { col, ..range.start }, end: CellRef { col, ..range.end } } });
        }
        let (lo, hi) = self.span(range.start.col, range.end.col)?;
        Some(Area { sheet: edited, range: RangeRef { start: CellRef { col: lo, ..range.start }, end: CellRef { col: hi, ..range.end } } })
    }
}

/// The window part of a sorted formula row: the count of columns before the window (`lo`), before
/// `split_col` and before the window's far end (`far`), in one pass over the row's short list.
#[inline]
fn block_row_counts(row_cols: &[(u32, Node)], lo: u32, far: u32, split_col: u32) -> (usize, usize, usize) {
    let (mut start, mut split, mut end) = (0usize, 0usize, 0usize);
    for &(col, _) in row_cols {
        if col >= far {
            break;
        }
        end += 1;
        if col < lo {
            start += 1;
        }
        if col < split_col {
            split += 1;
        }
    }
    (start, split, end)
}

/// Parked worker threads for a large column move's graph patch (never on wasm). The node rows of
/// a sheet and the precedent column maps are independent; the threads are created once (on the
/// first large patch) and wait on their own channels, so a busy host does not pay for new threads
/// on every command. A job owns the rows or maps it processes and sends them back over the call's
/// return channel.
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
                if std::thread::Builder::new().name(format!("gridcraft-graph-{index}")).spawn(move || worker(rx)).is_ok() {
                    senders.push(tx);
                }
            }
            let workers = senders.len();
            Pool { senders: Mutex::new(senders), workers }
        })
    }

    fn worker(rx: Receiver<Job>) {
        while let Ok(job) = rx.recv() {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(job));
        }
    }

    /// The threads the pool keeps parked.
    pub(super) fn workers() -> usize {
        pool().workers
    }

    /// Runs each job on its own parked thread (any job past the pool's threads runs here) and waits
    /// until every job signalled completion or its thread went away.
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

/// Rows of a sheet's node table a large column move patches in parallel: a row is independent of
/// every other row, so the chunked table is split at chunk boundaries and each worker returns its
/// moved keys, dropped sets and the highest precedent end.
const BLOCK_PARALLEL_MIN_NODES: usize = 4096;
const BLOCK_PATCH_WORKERS: usize = 8;

/// One row chunk of a sheet's node table, as a parked worker receives and hands it back.
type BlockChunk = Option<Box<[RowCols]>>;
type BlockChunkGroup = (usize, Vec<BlockChunk>);
type BlockChunkDone = (usize, Vec<BlockChunk>, BlockPatchOut);

/// What one worker of [`patch_block_chunks`] collected: the nodes that go back for resolution, the
/// dropped keys whose dependent sets take the slow path, the removed node count and the highest
/// precedent end the patch left behind.
struct BlockPatchOut {
    rederive: Vec<Key>,
    dropped: HashSet<Key>,
    again: Vec<(Key, Vec<Area>)>,
    removed: usize,
    end_row: u32,
    end_col: u32,
    any_end: bool,
}

impl BlockPatchOut {
    fn new() -> Self {
        BlockPatchOut { rederive: Vec::new(), dropped: HashSet::default(), again: Vec::new(), removed: 0, end_row: 0, end_col: 0, any_end: false }
    }
}

/// Patches the formula rows of `chunks` (starting at chunk index `origin`) for a block column move:
/// the moved nodes' columns are permuted in place and their areas mapped, stationary nodes reading
/// a moved column have their areas mapped too.
fn patch_block_chunks(
    chunks: &mut [BlockChunk],
    origin: usize,
    edited_sheet: usize,
    block: Block,
    split_col: u32,
    mapped: &[u32],
    out: &mut BlockPatchOut,
) {
    let mut bad_stationary: Vec<usize> = Vec::new();
    let mut bad_window: Vec<(usize, u32, u32)> = Vec::new();
    for (local_chunk, chunk) in chunks.iter_mut().enumerate() {
        let Some(chunk) = chunk else { continue };
        let chunk_at = origin + local_chunk;
        for (offset, cols) in chunk.iter_mut().enumerate() {
            if cols.is_empty() {
                continue;
            }
            let row = (chunk_at * ROW_CHUNK + offset) as u32;
            patch_block_row(row, cols, edited_sheet, block, split_col, mapped, out, &mut bad_stationary, &mut bad_window);
        }
    }
}

/// Maps the stationary formulas of a row (outside the window `start..end`) that read the moved
/// columns; one whose range crosses the window's edge is listed in `bad_stationary` and handled
/// by the caller. Returns whether any area was mapped.
#[allow(clippy::too_many_arguments)]
fn map_stationary_rows(
    row_cols: &mut [(u32, Node)],
    edited_sheet: usize,
    block: Block,
    mapped: &[u32],
    start: usize,
    end: usize,
    len: usize,
    out: &mut BlockPatchOut,
    bad_stationary: &mut Vec<usize>,
) {
    for (side_start, side_end) in [(0, start), (end, len)] {
        for (i, (_, node)) in row_cols.iter_mut().enumerate().take(side_end).skip(side_start) {
            let intersects;
            let boundary;
            if node.areas.len() == 1 {
                let area = node.areas[0];
                intersects = area.sheet == edited_sheet && area.range.end.col >= block.lo && area.range.start.col < block.far;
                boundary = intersects && area.range.start.col != area.range.end.col && block.span(area.range.start.col, area.range.end.col).is_none();
            } else {
                intersects = node.areas.iter().any(|a| a.sheet == edited_sheet && a.range.end.col >= block.lo && a.range.start.col < block.far);
                boundary = node.areas.iter().any(|a| {
                    a.sheet == edited_sheet
                        && a.range.end.col >= block.lo
                        && a.range.start.col < block.far
                        && a.range.start.col != a.range.end.col
                        && block.span(a.range.start.col, a.range.end.col).is_none()
                });
            }
            if boundary {
                bad_stationary.push(i);
                continue;
            }
            if !intersects {
                continue;
            }
            for area in node.areas.iter_mut() {
                if area.sheet != edited_sheet {
                    continue;
                }
                if let Some(mapped_area) = block.area(*area, edited_sheet, mapped) {
                    out.any_end = true;
                    out.end_row = out.end_row.max(mapped_area.range.end.row);
                    out.end_col = out.end_col.max(mapped_area.range.end.col);
                    *area = mapped_area;
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn patch_block_row(
    row: u32,
    cols: &mut RowCols,
    edited_sheet: usize,
    block: Block,
    split_col: u32,
    mapped: &[u32],
    out: &mut BlockPatchOut,
    bad_stationary: &mut Vec<usize>,
    bad_window: &mut Vec<(usize, u32, u32)>,
) {
    #[cfg(test)]
    if cols.is_inline() {
        note_inline_row_cols();
    }
    let len = cols.len();
    if len == 0 {
        return;
    }
    let (mut start, mut split, mut end) = {
        let row_cols: &[(u32, Node)] = cols;
        block_row_counts(row_cols, block.lo, block.far, split_col)
    };
    // Stationary formulas outside the window: one reading the moved columns has its areas mapped;
    // one whose range crosses the window's edge goes back for resolution from the workbook.
    bad_stationary.clear();
    {
        let row_cols: &mut [(u32, Node)] = cols;
        map_stationary_rows(row_cols, edited_sheet, block, mapped, start, end, len, out, bad_stationary);
    }
    if !bad_stationary.is_empty() {
        for &i in bad_stationary.iter().rev() {
            let (col, node) = cols.remove_at(i);
            let areas = node.areas.to_vec();
            out.again.push(((edited_sheet, CellRef::new(row, col)), areas));
            out.removed += 1;
        }
        let row_cols: &[(u32, Node)] = cols;
        (start, split, end) = block_row_counts(row_cols, block.lo, block.far, split_col);
    }
    // Moved formulas in the window: their keys take the new columns and their areas move with the
    // block. A range crossing the window's edge sends its node back for resolution from the
    // workbook.
    bad_window.clear();
    if end > start {
        let row_cols: &mut [(u32, Node)] = cols;
        for (offset, (col, node)) in row_cols[start..end].iter_mut().enumerate() {
            #[cfg(test)]
            if node.areas.is_inline() {
                note_inline_area_map();
            }
            let mut bad = false;
            for area in node.areas.iter_mut() {
                match block.area(*area, edited_sheet, mapped) {
                    Some(mapped_area) => {
                        if mapped_area.sheet == edited_sheet {
                            out.any_end = true;
                            out.end_row = out.end_row.max(mapped_area.range.end.row);
                            out.end_col = out.end_col.max(mapped_area.range.end.col);
                        }
                        *area = mapped_area;
                    }
                    None => {
                        bad = true;
                        break;
                    }
                }
            }
            if bad {
                let old = *col;
                let new_col = mapped[(old - block.lo) as usize];
                bad_window.push((start + offset, old, new_col));
                continue;
            }
            #[cfg(test)]
            note_block_node_direct_insert();
        }
    }
    if !bad_window.is_empty() {
        for &(_, col, new_col) in bad_window.iter() {
            out.dropped.insert((edited_sheet, CellRef::new(row, col)));
            out.rederive.push((edited_sheet, CellRef::new(row, new_col)));
        }
        for &(i, _, _) in bad_window.iter().rev() {
            cols.remove_at(i);
            out.removed += 1;
        }
        let row_cols: &[(u32, Node)] = cols;
        (start, split, end) = block_row_counts(row_cols, block.lo, block.far, split_col);
    }
    if end > start {
        // The window's columns swap their two ascending segments: a rotation puts the row back in
        // column order, then the columns take their new values without a per-node lookup.
        let displaced_len = if block.to > block.from { end - split } else { split - start };
        let block_len = if block.to > block.from { split - start } else { end - split };
        let first_len = if block.to > block.from { block_len } else { displaced_len };
        let row_len = {
            let row_cols: &[(u32, Node)] = cols;
            row_cols.len()
        };
        let row_cols: &mut [(u32, Node)] = cols;
        let window = &mut row_cols[start..end];
        if row_len > 1 && first_len > 0 && first_len < window.len() {
            window.rotate_left(first_len);
            #[cfg(test)]
            note_block_row_rotation();
        }
        if block.to > block.from {
            let (displaced, blockpart) = window.split_at_mut(displaced_len);
            for (col, _) in displaced.iter_mut() {
                *col -= block.count;
            }
            for (col, _) in blockpart.iter_mut() {
                *col = block.to + (*col - block.from);
            }
        } else {
            let (blockpart, displaced) = window.split_at_mut(block_len);
            for (col, _) in blockpart.iter_mut() {
                *col = block.to + (*col - block.from);
            }
            for (col, _) in displaced.iter_mut() {
                *col += block.count;
            }
        }
    }
}

/// A precedent map handed to a worker or remapped in place: its column key and rows.
type BlockMap = ((usize, u32), RowMap);

/// Remaps every precedent column's dependent rows through a block move: one parked-pool job per
/// run of row maps for a large sheet (each map independent), or one pass with `scratch` on the
/// calling thread for a small one. The block permutation carries the moving column keys too.
fn remap_block_maps(
    cell_deps: &mut HashMap<(usize, u32), RowMap>,
    edited: usize,
    block: &Block,
    mapped: &Arc<[u32]>,
    parallel: bool,
    scratch: &mut Vec<Key>,
) {
    #[cfg(not(target_arch = "wasm32"))]
    if parallel && cell_deps.len() > 1 {
        let entries: Vec<BlockMap> = std::mem::take(cell_deps).into_iter().collect();
        let workers = pool::workers().clamp(1, BLOCK_PATCH_WORKERS).min(entries.len().max(1));
        let per = entries.len().div_ceil(workers).max(1);
        let mut groups: Vec<Vec<BlockMap>> = Vec::new();
        for (i, entry) in entries.into_iter().enumerate() {
            if i % per == 0 {
                groups.push(Vec::with_capacity(per));
            }
            if let Some(group) = groups.last_mut() {
                group.push(entry);
            }
        }
        let jobs_len = groups.len();
        let (tx, rx) = std::sync::mpsc::channel();
        let mut jobs: Vec<Box<dyn FnOnce() + Send + 'static>> = Vec::with_capacity(jobs_len);
        for group in groups {
            let tx = tx.clone();
            let mapped = Arc::clone(mapped);
            let block = *block;
            jobs.push(Box::new(move || {
                let payload = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    let mut scratch: Vec<Key> = Vec::new();
                    let mut out: Vec<BlockMap> = Vec::with_capacity(group.len());
                    for ((sheet, col), mut rows) in group {
                        rows.remap_block(edited, &block, &mapped, &mut scratch);
                        let new_col = if sheet == edited { block.col(col) } else { col };
                        out.push(((sheet, new_col), rows));
                    }
                    out
                }));
                let _ = tx.send(payload);
            }));
        }
        drop(tx);
        pool::run(jobs);
        let mut remapped: Vec<BlockMap> = Vec::new();
        let mut panic = None;
        for _ in 0..jobs_len {
            match rx.recv() {
                Ok(Ok(mut part)) => remapped.append(&mut part),
                Ok(Err(payload)) => panic = Some(payload),
                Err(_) => {}
            }
        }
        if let Some(payload) = panic {
            std::panic::resume_unwind(payload);
        }
        for (key, rows) in remapped {
            if !rows.is_empty() {
                cell_deps.insert(key, rows);
            }
        }
        return;
    }
    let moving = take_where(cell_deps, |&(sheet, col)| sheet == edited && block.col(col) != col);
    for rows in cell_deps.values_mut() {
        rows.remap_block(edited, block, mapped, scratch);
    }
    for ((sheet, col), mut rows) in moving {
        rows.remap_block(edited, block, mapped, scratch);
        let new_col = block.col(col);
        if !rows.is_empty() {
            cell_deps.insert((sheet, new_col), rows);
        }
    }
}

/// Formulas a node row usually holds: a sheet's row has a handful of formula columns, so up to
/// four `(col, node)` pairs live in the row entry itself instead of a heap list the graph walk
/// chases across memory.
const INLINE_COLS: usize = 4;

fn empty_row_items() -> [(u32, Node); INLINE_COLS] {
    std::array::from_fn(|_| (0, Node::default()))
}

/// One formula row's `(col, node)` pairs in column order: up to [`INLINE_COLS`] inline, more in
/// a vector.
#[derive(Clone, Debug)]
struct RowCols {
    len: u8,
    items: [(u32, Node); INLINE_COLS],
    heap: Option<Vec<(u32, Node)>>,
}

impl Default for RowCols {
    fn default() -> Self {
        RowCols { len: 0, items: empty_row_items(), heap: None }
    }
}

impl Deref for RowCols {
    type Target = [(u32, Node)];
    fn deref(&self) -> &[(u32, Node)] {
        match &self.heap {
            Some(cols) => cols,
            None => &self.items[..usize::from(self.len)],
        }
    }
}

impl DerefMut for RowCols {
    fn deref_mut(&mut self) -> &mut [(u32, Node)] {
        match &mut self.heap {
            Some(cols) => cols,
            None => &mut self.items[..usize::from(self.len)],
        }
    }
}

impl RowCols {
    #[cfg(test)]
    fn is_inline(&self) -> bool {
        self.heap.is_none()
    }

    fn get_col(&self, col: u32) -> Option<&Node> {
        let cols: &[(u32, Node)] = self;
        let i = cols.binary_search_by_key(&col, |&(c, _)| c).ok()?;
        Some(&cols[i].1)
    }

    /// Stores `node` at `col`, returning whether the column was new to this row.
    fn insert_col(&mut self, col: u32, node: Node) -> bool {
        if let Some(cols) = &mut self.heap {
            return match cols.binary_search_by_key(&col, |&(c, _)| c) {
                Ok(i) => {
                    cols[i].1 = node;
                    false
                }
                Err(i) => {
                    cols.insert(i, (col, node));
                    true
                }
            };
        }
        let n = usize::from(self.len);
        match self.items[..n].binary_search_by_key(&col, |&(c, _)| c) {
            Ok(i) => {
                self.items[i].1 = node;
                false
            }
            Err(i) => {
                if n < INLINE_COLS {
                    self.items[n] = (col, node);
                    for j in (i..n).rev() {
                        self.items.swap(j, j + 1);
                    }
                    self.len = (n + 1) as u8;
                    true
                } else {
                    let items = std::mem::replace(&mut self.items, empty_row_items());
                    let mut cols: Vec<(u32, Node)> = items.into_iter().collect();
                    cols.insert(i, (col, node));
                    self.len = 0;
                    self.heap = Some(cols);
                    true
                }
            }
        }
    }

    /// Takes the pair at `index` out of the row and returns it.
    fn remove_at(&mut self, index: usize) -> (u32, Node) {
        if let Some(cols) = &mut self.heap {
            return cols.remove(index);
        }
        let n = usize::from(self.len);
        for j in index..n - 1 {
            self.items.swap(j, j + 1);
        }
        let removed = std::mem::take(&mut self.items[n - 1]);
        self.len = (n - 1) as u8;
        removed
    }

    /// Takes the column `col` out of the row.
    fn remove_col(&mut self, col: u32) -> Option<Node> {
        let cols: &[(u32, Node)] = self;
        let i = cols.binary_search_by_key(&col, |&(c, _)| c).ok()?;
        Some(self.remove_at(i).1)
    }

    fn into_vec(self) -> Vec<(u32, Node)> {
        let RowCols { len, items, heap } = self;
        match heap {
            Some(cols) => cols,
            None => items.into_iter().take(usize::from(len)).collect(),
        }
    }
}

/// Dependents of one single-cell precedent row: one or two formula keys inline (the common case),
/// more in a set. A block column move permutes an inline key's column in place.
#[derive(Clone, Debug, Default)]
pub(super) enum Deps {
    #[default]
    None,
    One(Key),
    Two(Key, Key),
    Many(HashSet<Key>),
}

pub(super) enum DepsIter<'a> {
    Empty,
    One(Option<&'a Key>),
    Two(Option<&'a Key>, Option<&'a Key>),
    Many(std::collections::hash_set::Iter<'a, Key>),
}

impl<'a> Iterator for DepsIter<'a> {
    type Item = &'a Key;
    fn next(&mut self) -> Option<&'a Key> {
        match self {
            DepsIter::Empty => None,
            DepsIter::One(a) => a.take(),
            DepsIter::Two(a, b) => a.take().or_else(|| b.take()),
            DepsIter::Many(it) => it.next(),
        }
    }
}

impl Deps {
    fn is_empty(&self) -> bool {
        match self {
            Deps::None => true,
            Deps::One(_) | Deps::Two(..) => false,
            Deps::Many(set) => set.is_empty(),
        }
    }

    fn insert(&mut self, k: Key) {
        match self {
            Deps::None => *self = Deps::One(k),
            Deps::One(a) => {
                if *a != k {
                    *self = Deps::Two(*a, k);
                }
            }
            Deps::Two(a, b) => {
                if *a != k && *b != k {
                    let mut set = HashSet::default();
                    set.insert(*a);
                    set.insert(*b);
                    set.insert(k);
                    *self = Deps::Many(set);
                }
            }
            Deps::Many(set) => {
                set.insert(k);
            }
        }
    }

    fn remove(&mut self, k: &Key) -> bool {
        match self {
            Deps::None => false,
            Deps::One(a) => {
                if a == k {
                    *self = Deps::None;
                    true
                } else {
                    false
                }
            }
            Deps::Two(a, b) => {
                if a == k {
                    *self = Deps::One(*b);
                    true
                } else if b == k {
                    *self = Deps::One(*a);
                    true
                } else {
                    false
                }
            }
            Deps::Many(set) => set.remove(k),
        }
    }

    fn iter(&self) -> DepsIter<'_> {
        match self {
            Deps::None => DepsIter::Empty,
            Deps::One(a) => DepsIter::One(Some(a)),
            Deps::Two(a, b) => DepsIter::Two(Some(a), Some(b)),
            Deps::Many(set) => DepsIter::Many(set.iter()),
        }
    }

    /// Moves this row's dependent keys through a block column move: an inline key's column is
    /// assigned in place (no hash set rebuild), a larger set keeps the set remap.
    #[inline(always)]
    fn remap_block(&mut self, edited: usize, block: &Block, mapped: &[u32], scratch: &mut Vec<Key>) {
        match self {
            Deps::None => {}
            Deps::One(k) => {
                #[cfg(test)]
                note_inline_dep_map();
                if k.0 == edited {
                    let col = k.1.col;
                    if col >= block.lo && col < block.far {
                        k.1.col = mapped[(col - block.lo) as usize];
                    }
                }
            }
            Deps::Two(a, b) => {
                #[cfg(test)]
                note_inline_dep_map();
                if a.0 == edited {
                    let col = a.1.col;
                    if col >= block.lo && col < block.far {
                        a.1.col = mapped[(col - block.lo) as usize];
                    }
                }
                if b.0 == edited {
                    let col = b.1.col;
                    if col >= block.lo && col < block.far {
                        b.1.col = mapped[(col - block.lo) as usize];
                    }
                }
            }
            Deps::Many(set) => {
                #[cfg(test)]
                note_heap_dep_map();
                remap_set_block(set, edited, block, mapped, scratch);
            }
        }
    }

    /// Moves this row's dependent keys with any structural edit and drops the ones resolved again.
    fn remap(&mut self, shift: &Shift, dropped: &HashSet<Key>, scratch: &mut Vec<Key>) {
        #[cfg(test)]
        note_remap_set();
        match self {
            Deps::None => {}
            Deps::One(k) => {
                if dropped.contains(k) {
                    *self = Deps::None;
                    return;
                }
                match map_key(shift, *k) {
                    Some(moved) => *k = moved,
                    None => *self = Deps::None,
                }
            }
            Deps::Two(a, b) => {
                let moved = |k: Key| if dropped.contains(&k) { None } else { map_key(shift, k) };
                let first = moved(*a);
                let second = moved(*b);
                *self = match (first, second) {
                    (Some(x), Some(y)) if x == y => Deps::One(x),
                    (Some(x), Some(y)) => Deps::Two(x, y),
                    (Some(x), None) | (None, Some(x)) => Deps::One(x),
                    (None, None) => Deps::None,
                };
            }
            Deps::Many(set) => remap_set(set, shift, dropped, scratch),
        }
    }

    /// [`Deps::remap`] for a row line edit of `edited`: a key on the edited sheet moves its row
    /// through the areas, a key on another sheet keeps its place, and a key resolved again is
    /// dropped. No shift dispatch or sheet match per key.
    fn remap_row_lines(&mut self, edited: usize, areas: &[(u32, u32)], insert: bool, dropped: &HashSet<Key>, scratch: &mut Vec<Key>) {
        let drop_any = !dropped.is_empty();
        let moved = |k: Key| -> Option<Key> {
            if drop_any && dropped.contains(&k) {
                return None;
            }
            if k.0 != edited {
                return Some(k);
            }
            map_lines(k.1.row, areas, insert, MAX_ROWS).map(|row| (edited, CellRef::new(row, k.1.col)))
        };
        match self {
            Deps::None => {}
            Deps::One(k) => match moved(*k) {
                Some(next) => *k = next,
                None => *self = Deps::None,
            },
            Deps::Two(a, b) => {
                let first = moved(*a);
                let second = moved(*b);
                *self = match (first, second) {
                    (Some(x), Some(y)) if x == y => Deps::One(x),
                    (Some(x), Some(y)) => Deps::Two(x, y),
                    (Some(x), None) | (None, Some(x)) => Deps::One(x),
                    (None, None) => Deps::None,
                };
            }
            Deps::Many(set) => remap_set_row_lines(set, edited, areas, insert, dropped, scratch),
        }
    }

    /// Whether any dependent key of this row moves or drops under the row line edit.
    #[inline]
    fn row_line_changes(&self, edited: usize, areas: &[(u32, u32)], insert: bool, dropped: &HashSet<Key>) -> bool {
        let drop_any = !dropped.is_empty();
        self.iter().any(|k| (drop_any && dropped.contains(k)) || row_line_key_changes(*k, edited, areas, insert))
    }
}

/// Moves one index set's dependent keys with a row line edit of `edited` and drops the ones
/// resolved again; a set whose keys all keep their seat is left alone.
fn remap_set_row_lines(set: &mut HashSet<Key>, edited: usize, areas: &[(u32, u32)], insert: bool, dropped: &HashSet<Key>, scratch: &mut Vec<Key>) {
    let drop_any = !dropped.is_empty();
    if !set.iter().any(|k| (drop_any && dropped.contains(k)) || row_line_key_changes(*k, edited, areas, insert)) {
        return;
    }
    scratch.clear();
    scratch.extend(set.drain());
    for &k in scratch.iter() {
        if drop_any && dropped.contains(&k) {
            continue;
        }
        if k.0 != edited {
            set.insert(k);
        } else if let Some(row) = map_lines(k.1.row, areas, insert, MAX_ROWS) {
            set.insert((edited, CellRef::new(row, k.1.col)));
        }
    }
}

/// Whether a dependent key moves with a row line edit of `edited`: only keys on that sheet whose
/// row a surviving area moves (a row deleted returns `None` from the mapping and counts too).
#[inline]
fn row_line_key_changes(k: Key, edited: usize, areas: &[(u32, u32)], insert: bool) -> bool {
    k.0 == edited && map_lines(k.1.row, areas, insert, MAX_ROWS) != Some(k.1.row)
}

/// Ordered rows of single-cell dependents: `row → Deps` in blocks of up to [`ROW_BLOCK`] sorted
/// rows. A column move remaps every row of a precedent column in one pass over contiguous memory
/// instead of descending a tree node per row, while a point lookup, an insertion or a removal
/// only touches one short block.
const ROW_BLOCK: usize = 64;

#[derive(Clone, Debug, Default)]
pub(super) struct RowMap {
    blocks: Vec<Vec<(u32, Deps)>>,
    len: usize,
}

impl RowMap {
    /// The first block whose last row is `key` or past it (`blocks.len()` when `key` is past every
    /// row the map holds).
    fn block_of(&self, key: u32) -> usize {
        self.blocks.partition_point(|block| block.last().is_some_and(|&(row, _)| row < key))
    }

    pub(super) fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub(super) fn get(&self, key: &u32) -> Option<&Deps> {
        let block = self.blocks.get(self.block_of(*key))?;
        let i = block.binary_search_by_key(key, |&(row, _)| row).ok()?;
        Some(&block[i].1)
    }

    pub(super) fn get_mut(&mut self, key: &u32) -> Option<&mut Deps> {
        let block_at = self.block_of(*key);
        let block = self.blocks.get_mut(block_at)?;
        let i = block.binary_search_by_key(key, |&(row, _)| row).ok()?;
        Some(&mut block[i].1)
    }

    /// The dependents of `key`, inserting an empty set when the row is new; the row's block splits
    /// once it outgrows [`ROW_BLOCK`].
    pub(super) fn slot(&mut self, key: u32) -> &mut Deps {
        if self.blocks.is_empty() {
            self.blocks.push(vec![(key, Deps::None)]);
            self.len += 1;
            return &mut self.blocks[0][0].1;
        }
        // Fast path: rebuilding the graph walks cells row by row, so most keys extend the last
        // block or open a new one past it.
        let last = self.blocks.len() - 1;
        if self.blocks[last].last().is_some_and(|&(row, _)| row < key) {
            if self.blocks[last].len() < ROW_BLOCK {
                self.blocks[last].push((key, Deps::None));
                self.len += 1;
                let pos = self.blocks[last].len() - 1;
                return &mut self.blocks[last][pos].1;
            }
            self.blocks.push(vec![(key, Deps::None)]);
            self.len += 1;
            return &mut self.blocks[last + 1][0].1;
        }
        let i = self.block_of(key);
        if i == self.blocks.len() {
            self.blocks.push(vec![(key, Deps::None)]);
            self.len += 1;
            return &mut self.blocks[i][0].1;
        }
        let pos = match self.blocks[i].binary_search_by_key(&key, |&(row, _)| row) {
            Ok(pos) => return &mut self.blocks[i][pos].1,
            Err(pos) => pos,
        };
        self.blocks[i].insert(pos, (key, Deps::None));
        self.len += 1;
        if self.blocks[i].len() <= ROW_BLOCK {
            return &mut self.blocks[i][pos].1;
        }
        let split = ROW_BLOCK / 2;
        let tail = self.blocks[i].split_off(split);
        let in_tail = pos >= split;
        self.blocks.insert(i + 1, tail);
        if in_tail { &mut self.blocks[i + 1][pos - split].1 } else { &mut self.blocks[i][pos].1 }
    }

    pub(super) fn remove(&mut self, key: &u32) -> Option<Deps> {
        let i = self.block_of(*key);
        let block = self.blocks.get_mut(i)?;
        let pos = block.binary_search_by_key(key, |&(row, _)| row).ok()?;
        let (_, deps) = block.remove(pos);
        self.len -= 1;
        if block.is_empty() {
            self.blocks.remove(i);
        }
        Some(deps)
    }

    pub(super) fn retain(&mut self, mut keep: impl FnMut(u32, &mut Deps) -> bool) {
        let mut removed = 0usize;
        for block in &mut self.blocks {
            let before = block.len();
            block.retain_mut(|(row, deps)| keep(*row, deps));
            removed += before - block.len();
        }
        self.len -= removed;
        self.blocks.retain(|block| !block.is_empty());
    }

    /// The rows in `lo..=hi` with their dependent sets, in row order.
    pub(super) fn range(&self, lo: u32, hi: u32) -> impl Iterator<Item = (u32, &Deps)> + '_ {
        let start = self.block_of(lo).min(self.blocks.len());
        self.blocks[start..].iter().take_while(move |block| block.first().is_some_and(|&(row, _)| row <= hi)).flat_map(move |block| {
            block.iter().map(|(row, deps)| (*row, deps)).skip_while(move |&(row, _)| row < lo).take_while(move |&(row, _)| row <= hi)
        })
    }

    /// Shifts the rows of a precedent column on the edited sheet in place for a row line edit:
    /// rows map monotonically to their new row (a deleted row drops its entry), each set's keys
    /// follow the same shift and a set that empties drops its row. The blocks stay sorted and no
    /// tree node or lookup is allocated per row.
    fn remap_row_lines(&mut self, edited: usize, areas: &[(u32, u32)], insert: bool, dropped: &HashSet<Key>, scratch: &mut Vec<Key>) {
        #[cfg(test)]
        note_row_line_dep_map();
        let mut removed = 0usize;
        for block in &mut self.blocks {
            let before = block.len();
            block.retain_mut(|(row, deps)| {
                let Some(mapped) = map_lines(*row, areas, insert, MAX_ROWS) else { return false };
                if deps.row_line_changes(edited, areas, insert, dropped) {
                    deps.remap_row_lines(edited, areas, insert, dropped, scratch);
                    if deps.is_empty() {
                        return false;
                    }
                }
                *row = mapped;
                true
            });
            removed += before - block.len();
        }
        self.len -= removed;
        self.blocks.retain(|block| !block.is_empty());
    }

    /// Moves every dependent key of this column through a block column move in one pass over its
    /// rows: the column's key moved whole, the sets' formula keys follow the permutation.
    fn remap_block(&mut self, edited: usize, block: &Block, mapped: &[u32], scratch: &mut Vec<Key>) {
        #[cfg(test)]
        BLOCK_DEP_MAPS.with(|maps| maps.set(maps.get() + 1));
        for (_, deps) in self.blocks.iter_mut().flat_map(|rows| rows.iter_mut()) {
            deps.remap_block(edited, block, mapped, scratch);
        }
    }
}

impl IntoIterator for RowMap {
    type Item = (u32, Deps);
    type IntoIter = std::iter::Flatten<std::vec::IntoIter<Vec<(u32, Deps)>>>;

    fn into_iter(self) -> Self::IntoIter {
        self.blocks.into_iter().flatten()
    }
}

#[derive(Clone, Debug, Default)]
pub(super) struct Node {
    pub(super) areas: Areas,
    /// The formula calls a volatile function (`NOW`, `TODAY`, `RAND`, `RANDBETWEEN`, `RANDARRAY`),
    /// itself or in a name it reads. Volatile formulas are also dynamic.
    pub(super) volatile: bool,
}

impl Node {
    #[inline]
    pub(super) fn new(areas: Areas, dynamic: bool, volatile: bool) -> Self {
        let mut areas = areas;
        areas.set_dynamic(dynamic);
        Node { areas, volatile }
    }

    #[inline]
    pub(super) fn is_dynamic(&self) -> bool {
        self.areas.is_dynamic()
    }
}

/// Rows a sheet's node map keeps in one chunk pointer: the rows of a sheet live in dense chunks
/// of [`ROW_CHUNK`] slots, so a row lookup is an index (no hash) and walking a sheet visits its
/// rows in order without sorting, while a sparse sheet only allocates the chunks that hold a
/// formula.
const ROW_CHUNK: usize = 64;

#[derive(Clone, Debug, Default)]
struct SheetRows {
    chunks: Vec<Option<Box<[RowCols]>>>,
}

impl SheetRows {
    fn chunk_of(&self, row: u32) -> Option<&[RowCols]> {
        let chunk = row as usize / ROW_CHUNK;
        self.chunks.get(chunk)?.as_deref()
    }

    fn get_row(&self, row: u32) -> Option<&RowCols> {
        let cols = self.chunk_of(row)?.get(row as usize % ROW_CHUNK)?;
        (!cols.is_empty()).then_some(cols)
    }

    fn get_row_mut(&mut self, row: u32) -> Option<&mut RowCols> {
        let chunk = row as usize / ROW_CHUNK;
        let cols = self.chunks.get_mut(chunk)?.as_deref_mut()?.get_mut(row as usize % ROW_CHUNK)?;
        (!cols.is_empty()).then_some(cols)
    }

    fn slot(&mut self, row: u32) -> &mut RowCols {
        let chunk = row as usize / ROW_CHUNK;
        if chunk >= self.chunks.len() {
            self.chunks.resize_with(chunk + 1, || None);
        }
        let chunk = self.chunks[chunk].get_or_insert_with(|| vec![RowCols::default(); ROW_CHUNK].into_boxed_slice());
        &mut chunk[row as usize % ROW_CHUNK]
    }

    fn rows(&self) -> impl Iterator<Item = (u32, &RowCols)> + '_ {
        self.chunks
            .iter()
            .enumerate()
            .filter_map(|(chunk_at, chunk)| {
                let chunk = chunk.as_deref()?;
                Some(
                    chunk
                        .iter()
                        .enumerate()
                        .filter_map(move |(offset, cols)| (!cols.is_empty()).then_some(((chunk_at * ROW_CHUNK + offset) as u32, cols))),
                )
            })
            .flatten()
    }

    fn rows_mut(&mut self) -> impl Iterator<Item = (u32, &mut RowCols)> + '_ {
        self.chunks
            .iter_mut()
            .enumerate()
            .filter_map(|(chunk_at, chunk)| {
                let chunk = chunk.as_deref_mut()?;
                Some(
                    chunk
                        .iter_mut()
                        .enumerate()
                        .filter_map(move |(offset, cols)| (!cols.is_empty()).then_some(((chunk_at * ROW_CHUNK + offset) as u32, cols))),
                )
            })
            .flatten()
    }
}

/// The formula nodes, grouped by sheet and row: `sheet` → chunked row table → the row's formulas
/// as `(col, node)` sorted by column. A column move keeps every row where it is and permutes the
/// columns inside each row, so the whole node index follows the move without rehashing a node per
/// formula or sorting a sheet's rows: the edited sheet's rows are walked in row order and each
/// row's short inline list maps its columns and rotates into its new column order in place.
#[derive(Clone, Debug, Default)]
pub(super) struct Nodes {
    sheets: Vec<SheetRows>,
    len: usize,
}

impl Nodes {
    pub(super) fn len(&self) -> usize {
        self.len
    }

    pub(super) fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub(super) fn get(&self, k: &Key) -> Option<&Node> {
        let (sheet, cell) = *k;
        self.sheets.get(sheet)?.get_row(cell.row)?.get_col(cell.col)
    }

    pub(super) fn contains_key(&self, k: &Key) -> bool {
        self.get(k).is_some()
    }

    pub(super) fn insert(&mut self, k: Key, node: Node) {
        let (sheet, cell) = k;
        if sheet >= self.sheets.len() {
            self.sheets.resize_with(sheet + 1, SheetRows::default);
        }
        let cols = self.sheets[sheet].slot(cell.row);
        if cols.insert_col(cell.col, node) {
            self.len += 1;
        }
    }

    pub(super) fn remove(&mut self, k: &Key) -> Option<Node> {
        let (sheet, cell) = *k;
        let rows = self.sheets.get_mut(sheet)?;
        let cols = rows.get_row_mut(cell.row)?;
        let node = cols.remove_col(cell.col)?;
        self.len -= 1;
        Some(node)
    }

    pub(super) fn all_keys(&self) -> Vec<Key> {
        let mut out = Vec::with_capacity(self.len);
        for (sheet, rows) in self.sheets.iter().enumerate() {
            for (row, cols) in rows.rows() {
                for &(col, _) in cols.iter() {
                    out.push((sheet, CellRef::new(row, col)));
                }
            }
        }
        out
    }

    pub(super) fn keys_where(&self, pred: impl Fn(Key, &Node) -> bool) -> Vec<Key> {
        let mut out = Vec::new();
        for (sheet, rows) in self.sheets.iter().enumerate() {
            for (row, cols) in rows.rows() {
                for (col, node) in cols.iter() {
                    let key = (sheet, CellRef::new(row, *col));
                    if pred(key, node) {
                        out.push(key);
                    }
                }
            }
        }
        out
    }

    pub(super) fn for_each_mut(&mut self, mut f: impl FnMut(Key, &mut Node)) {
        for (sheet, rows) in self.sheets.iter_mut().enumerate() {
            for (row, cols) in rows.rows_mut() {
                for (col, node) in cols.iter_mut() {
                    f((sheet, CellRef::new(row, *col)), node);
                }
            }
        }
    }

    /// Walks every node row in `(sheet, row)` order with its formulas in column order, without
    /// collecting a row list first: a column move's plan lists each formula once straight from
    /// the chunked row table, with no reverse-index collection and no sort of the whole plan.
    pub(super) fn for_each_row(&self, mut f: impl FnMut(usize, u32, &[(u32, Node)])) {
        for (sheet, rows) in self.sheets.iter().enumerate() {
            for (row, cols) in rows.rows() {
                #[cfg(test)]
                PLAN_DIRECT_ROWS.with(|seen| seen.set(seen.get() + 1));
                f(sheet, row, cols);
            }
        }
    }

    pub(super) fn take_where(&mut self, mut take: impl FnMut(Key) -> bool) -> Vec<(Key, Node)> {
        let mut out = Vec::new();
        for (sheet, rows) in self.sheets.iter_mut().enumerate() {
            for (row, cols) in rows.rows_mut() {
                let mut i = 0;
                while i < cols.len() {
                    let col = cols[i].0;
                    let key = (sheet, CellRef::new(row, col));
                    if take(key) {
                        let (_, node) = cols.remove_at(i);
                        out.push((key, node));
                        self.len -= 1;
                    } else {
                        i += 1;
                    }
                }
            }
        }
        out
    }

    pub(super) fn into_entries(self) -> Vec<(Key, Node)> {
        let mut out = Vec::with_capacity(self.len);
        for (sheet, rows) in self.sheets.into_iter().enumerate() {
            for (chunk_at, chunk) in rows.chunks.into_iter().enumerate() {
                let Some(chunk) = chunk else { continue };
                for (offset, cols) in chunk.into_vec().into_iter().enumerate() {
                    let row = (chunk_at * ROW_CHUNK + offset) as u32;
                    for (col, node) in cols.into_vec() {
                        out.push(((sheet, CellRef::new(row, col)), node));
                    }
                }
            }
        }
        out
    }
}

/// Ranges wider than this many columns go to the per-sheet wide index instead of per-column ones.
const WIDE: u32 = 64;

/// Insertions an [`Intervals`] keeps aside (scanned by every query) before merging them in.
const PENDING: usize = 32;

/// Row intervals `[r0, r1]`, each with a payload, answering "which intervals overlap rows
/// `a..=b`?" in O(log n + k).
///
/// The intervals are sorted by start with an implicit segment tree of their largest end, so a query
/// only descends into subtrees that hold a match. Removals mark entries dead (re-inserting one
/// revives it); insertions wait in a small sorted set. [`Intervals::settle`] merges them and drops
/// dead entries once either grows, so mutations cost O(log n) amortised.
#[derive(Clone, Debug)]
pub(super) struct Intervals<T> {
    /// Sorted, without duplicates.
    items: Vec<(u32, u32, T)>,
    dead: Vec<bool>,
    dead_count: usize,
    /// Segment tree over `items`: node `i` has children `2i` and `2i + 1`, leaves start at
    /// `max_end.len() / 2`. Each node holds the largest end below it (dead entries included).
    max_end: Vec<u32>,
    /// Inserted since the last merge.
    pending: BTreeSet<(u32, u32, T)>,
}

impl<T> Default for Intervals<T> {
    fn default() -> Self {
        Intervals { items: Vec::new(), dead: Vec::new(), dead_count: 0, max_end: Vec::new(), pending: BTreeSet::new() }
    }
}

impl<T: Copy + Ord> Intervals<T> {
    pub(super) fn is_empty(&self) -> bool {
        self.items.len() == self.dead_count && self.pending.is_empty()
    }

    pub(super) fn insert(&mut self, r0: u32, r1: u32, t: T) {
        let it = (r0, r1, t);
        if let Ok(i) = self.items.binary_search(&it) {
            if let Some(d) = self.dead.get_mut(i)
                && *d
            {
                *d = false;
                self.dead_count -= 1;
            }
            return;
        }
        self.pending.insert(it);
    }

    pub(super) fn remove(&mut self, r0: u32, r1: u32, t: T) {
        let it = (r0, r1, t);
        if let Ok(i) = self.items.binary_search(&it) {
            if let Some(d) = self.dead.get_mut(i)
                && !*d
            {
                *d = true;
                self.dead_count += 1;
            }
            return;
        }
        self.pending.remove(&it);
    }

    /// Merges pending insertions and drops dead entries when there are enough of them.
    pub(super) fn settle(&mut self) {
        if self.pending.len() <= PENDING && self.dead_count <= (self.items.len() / 2).max(PENDING) {
            return;
        }
        let mut all: Vec<(u32, u32, T)> = Vec::with_capacity(self.items.len() - self.dead_count + self.pending.len());
        all.extend(self.items.iter().zip(&self.dead).filter(|(_, d)| !**d).map(|(it, _)| *it));
        all.extend(std::mem::take(&mut self.pending));
        // Two sorted runs: the stable sort merges them in linear time.
        all.sort();
        all.dedup();
        self.max_end = max_end_tree(&all);
        self.dead = vec![false; all.len()];
        self.dead_count = 0;
        self.items = all;
    }

    /// Moves every entry through `map` (returning `None` for one the edit removed) without
    /// re-sorting what stays in order: a shift is monotone, so the sorted items keep their order
    /// and only the tree is rebuilt, in linear time. Dead entries are dropped here.
    pub(super) fn remap(&mut self, mut map: impl FnMut(u32, u32, T) -> Option<(u32, u32, T)>) {
        let items = std::mem::take(&mut self.items);
        let dead = std::mem::take(&mut self.dead);
        let mut live: Vec<(u32, u32, T)> = Vec::with_capacity(items.len());
        for (i, (r0, r1, t)) in items.into_iter().enumerate() {
            if dead.get(i).copied().unwrap_or(false) {
                continue;
            }
            if let Some(it) = map(r0, r1, t) {
                live.push(it);
            }
        }
        let pending = std::mem::take(&mut self.pending);
        let mut next_pending = BTreeSet::new();
        for (r0, r1, t) in pending {
            if let Some(it) = map(r0, r1, t) {
                next_pending.insert(it);
            }
        }
        // A monotone mapping keeps the order; only entries that collapsed onto one start (a
        // deletion) can tie, and the payload may order them differently, so check before sorting.
        if !live.windows(2).all(|w| w[0] <= w[1]) {
            live.sort();
        }
        self.max_end = max_end_tree(&live);
        self.dead = vec![false; live.len()];
        self.dead_count = 0;
        self.items = live;
        self.pending = next_pending;
    }

    /// Calls `f` for every interval overlapping rows `a..=b` (`r0 <= b && r1 >= a`). Returns the
    /// number of tree nodes visited.
    pub(super) fn query(&self, a: u32, b: u32, f: &mut dyn FnMut(&T)) -> usize {
        for it in &self.pending {
            if it.0 <= b && it.1 >= a {
                f(&it.2);
            }
        }
        // Entries before `p` start at or before row `b`.
        let p = self.items.partition_point(|it| it.0 <= b);
        if p == 0 {
            return 0;
        }
        self.walk(1, 0, self.max_end.len() / 2, p, a, f)
    }

    /// [`Intervals::query`] that skips entries an earlier call with the same `taken` already
    /// took (and whole subtrees of them), so that a series of queries lists each interval once in
    /// all. `f` answers whether it took the entry; one it declines is offered again later.
    /// `taken` belongs to this index as it is now; start it empty. Pending insertions (a few at
    /// most after [`Intervals::settle`]) are offered every time.
    pub(super) fn query_untaken(&self, a: u32, b: u32, taken: &mut Vec<bool>, f: &mut dyn FnMut(&T) -> bool) {
        for it in &self.pending {
            if it.0 <= b && it.1 >= a {
                f(&it.2);
            }
        }
        let p = self.items.partition_point(|it| it.0 <= b);
        if p == 0 {
            return;
        }
        if taken.len() != self.max_end.len() {
            *taken = vec![false; self.max_end.len()];
        }
        self.walk_untaken(1, 0, self.max_end.len() / 2, p, a, taken, f);
    }

    /// Returns whether everything under `node` has now been reported (or is dead).
    #[allow(clippy::too_many_arguments)]
    fn walk_untaken(&self, node: usize, lo: usize, hi: usize, p: usize, a: u32, taken: &mut [bool], f: &mut dyn FnMut(&T) -> bool) -> bool {
        if taken.get(node).copied().unwrap_or(true) {
            return true;
        }
        if lo >= p || self.max_end.get(node).is_none_or(|m| *m < a) {
            return false;
        }
        let done = if hi - lo <= 1 {
            match (self.items.get(lo), self.dead.get(lo)) {
                (Some(it), Some(false)) if it.1 >= a => f(&it.2),
                (Some(_), Some(true)) => true,
                _ => false,
            }
        } else {
            let mid = lo + (hi - lo) / 2;
            let left = self.walk_untaken(2 * node, lo, mid, p, a, taken, f);
            let right = self.walk_untaken(2 * node + 1, mid, hi, p, a, taken, f);
            left && right
        };
        if done && let Some(slot) = taken.get_mut(node) {
            *slot = true;
        }
        done
    }

    fn walk(&self, node: usize, lo: usize, hi: usize, p: usize, a: u32, f: &mut dyn FnMut(&T)) -> usize {
        if lo >= p || self.max_end.get(node).is_none_or(|m| *m < a) {
            return 1;
        }
        if hi - lo <= 1 {
            if let (Some(it), Some(false)) = (self.items.get(lo), self.dead.get(lo))
                && it.1 >= a
            {
                f(&it.2);
            }
            return 1;
        }
        let mid = lo + (hi - lo) / 2;
        1 + self.walk(2 * node, lo, mid, p, a, f) + self.walk(2 * node + 1, mid, hi, p, a, f)
    }
}

/// The implicit segment tree over sorted `items`: node `i` (children `2i`, `2i + 1`) holds the
/// largest end below it, leaves start at `max_end.len() / 2`.
fn max_end_tree<T>(items: &[(u32, u32, T)]) -> Vec<u32> {
    let size = items.len().next_power_of_two();
    let mut max_end = vec![0; 2 * size];
    if let Some(leaves) = max_end.get_mut(size..) {
        for (slot, it) in leaves.iter_mut().zip(items) {
            *slot = it.1;
        }
    }
    for i in (1..size).rev() {
        let m = max_end.get(2 * i).copied().unwrap_or(0).max(max_end.get(2 * i + 1).copied().unwrap_or(0));
        if let Some(slot) = max_end.get_mut(i) {
            *slot = m;
        }
    }
    max_end
}

/// Range-index entries one dependency walk has already listed (see [`Graph::dependents_untaken`]).
#[derive(Default)]
pub(super) struct Taken {
    cols: HashMap<(usize, u32), Vec<bool>>,
    wide: HashMap<usize, Vec<bool>>,
}

#[derive(Clone, Debug, Default)]
pub struct Graph {
    pub(super) nodes: Nodes,
    /// (sheet, col) → row → dependents of single-cell precedents: a point lookup is two map
    /// lookups, a range query over whole columns reaches only the columns it names, and a column
    /// move walks each column's rows as contiguous blocks ([`RowMap`]).
    cell_deps: HashMap<(usize, u32), RowMap>,
    /// (sheet, col) → row intervals of the ranges (up to `WIDE` columns) that cover the column
    col_deps: HashMap<(usize, u32), Intervals<Key>>,
    /// sheet → row intervals of wider ranges, with their columns: (first, last, dependent)
    wide_deps: HashMap<usize, Intervals<(u32, u32, Key)>>,
    pub(super) dynamic: HashSet<Key>,
    /// Formulas that read their own cell's position (`ROW()`/`COLUMN()` with no argument): they
    /// have no precedent area to carry a structural edit, so the patch moves their keys with the
    /// cells and recalculates the ones the edit moves to a new seat.
    positioned: HashSet<Key>,
    /// Per sheet, the furthest row and column any precedent area reaches. An edit only raises it
    /// (a removal leaves it high, which costs a walk at worst), so a line past it reads nothing.
    ends: HashMap<usize, (u32, u32)>,
    /// Range indexes changed since the last [`Graph::settle`].
    unsettled_cols: HashSet<(usize, u32)>,
    unsettled_wide: HashSet<usize>,
}

/// A formula's precedents split by shape: single cells, column intervals and wide ranges.
type Entries = (Vec<Key>, Vec<(usize, u32, u32, u32)>, Vec<(usize, RangeRef)>);

impl Graph {
    pub fn len(&self) -> usize {
        self.nodes.len()
    }
    pub fn is_empty(&self) -> bool {
        self.nodes.is_empty()
    }

    /// Index entries of a formula's precedents, without duplicates: single cells, column
    /// intervals and wide ranges.
    fn entries(areas: &[Area]) -> Entries {
        let (mut cells, mut cols, mut wide) = (Vec::new(), Vec::new(), Vec::new());
        for a in areas {
            if a.range.is_single() {
                cells.push((a.sheet, a.range.start));
            } else if a.range.width() > WIDE {
                wide.push((a.sheet, a.range));
            } else {
                for c in a.range.start.col..=a.range.end.col {
                    cols.push((a.sheet, c, a.range.start.row, a.range.end.row));
                }
            }
        }
        cells.sort_unstable();
        cells.dedup();
        cols.sort_unstable();
        cols.dedup();
        wide.sort_unstable_by_key(|(s, r)| (*s, r.start, r.end));
        wide.dedup();
        (cells, cols, wide)
    }

    pub(super) fn insert(&mut self, k: Key, node: Node) {
        self.remove(k);
        for area in node.areas.iter() {
            self.note_end(area.sheet, area.range);
        }
        let (cells, cols, wide) = Self::entries(&node.areas);
        for (sheet, cell) in cells {
            self.cell_deps.entry((sheet, cell.col)).or_default().slot(cell.row).insert(k);
        }
        for (s, c, r0, r1) in cols {
            self.col_deps.entry((s, c)).or_default().insert(r0, r1, k);
            self.unsettled_cols.insert((s, c));
        }
        for (s, r) in wide {
            self.wide_deps.entry(s).or_default().insert(r.start.row, r.end.row, (r.start.col, r.end.col, k));
            self.unsettled_wide.insert(s);
        }
        if node.is_dynamic() {
            self.dynamic.insert(k);
        }
        self.nodes.insert(k, node);
    }

    /// Marks `k` as reading its own cell's position (or clears the mark when it no longer does).
    pub(super) fn set_positioned(&mut self, k: Key, on: bool) {
        if on {
            self.positioned.insert(k);
        } else {
            self.positioned.remove(&k);
        }
    }

    pub(super) fn remove(&mut self, k: Key) {
        let Some(old) = self.nodes.remove(&k) else { return };
        self.unindex(k, &old.areas);
    }

    /// Drops the reverse-index entries of a formula keyed `k` with precedent `areas`, leaving
    /// the node map alone: a patch that rebuilds the node map takes the keys out whichever way
    /// the edit sends them.
    fn unindex(&mut self, k: Key, areas: &[Area]) {
        let (cells, cols, wide) = Self::entries(areas);
        for (sheet, cell) in cells {
            let key = (sheet, cell.col);
            let mut drop_col = false;
            if let Some(rows) = self.cell_deps.get_mut(&key) {
                let mut drop_row = false;
                if let Some(v) = rows.get_mut(&cell.row) {
                    v.remove(&k);
                    drop_row = v.is_empty();
                }
                if drop_row {
                    rows.remove(&cell.row);
                }
                drop_col = rows.is_empty();
            }
            if drop_col {
                self.cell_deps.remove(&key);
            }
        }
        for (s, c, r0, r1) in cols {
            if let Some(v) = self.col_deps.get_mut(&(s, c)) {
                v.remove(r0, r1, k);
                self.unsettled_cols.insert((s, c));
            }
        }
        for (s, r) in wide {
            if let Some(v) = self.wide_deps.get_mut(&s) {
                v.remove(r.start.row, r.end.row, (r.start.col, r.end.col, k));
                self.unsettled_wide.insert(s);
            }
        }
        self.dynamic.remove(&k);
        self.positioned.remove(&k);
    }

    /// Tidies the range indexes changed by `insert`/`remove` (queries stay correct without it,
    /// just slower).
    pub(super) fn settle(&mut self) {
        for key in std::mem::take(&mut self.unsettled_cols) {
            if let Some(v) = self.col_deps.get_mut(&key) {
                v.settle();
                if v.is_empty() {
                    self.col_deps.remove(&key);
                }
            }
        }
        for key in std::mem::take(&mut self.unsettled_wide) {
            if let Some(v) = self.wide_deps.get_mut(&key) {
                v.settle();
                if v.is_empty() {
                    self.wide_deps.remove(&key);
                }
            }
        }
    }

    /// The precedent ends the patch left: a sheet map re-indexes every one of them, so the old map
    /// is dropped first; a line edit only raises what its areas grew to (a removal leaves the old,
    /// higher end, which costs a walk at worst).
    fn apply_ends(&mut self, shift: &Shift, ends: Vec<(usize, RangeRef)>) {
        if matches!(shift, Shift::Sheets(_)) {
            self.ends.clear();
        }
        for (sheet, range) in ends {
            self.note_end(sheet, range);
        }
    }

    /// Raises the furthest row and column `sheet` has a precedent area at.
    fn note_end(&mut self, sheet: usize, range: RangeRef) {
        let ends = self.ends.entry(sheet).or_insert((0, 0));
        ends.0 = ends.0.max(range.end.row);
        ends.1 = ends.1.max(range.end.col);
    }

    /// Whether any precedent area on `sheet` reaches line `at` or past it on `axis`. `false` means
    /// no formula can read the sheet there, so a line edit's plan is just the dynamic formulas.
    pub fn reaches(&self, sheet: usize, axis: Axis, at: u32) -> bool {
        let Some((row, col)) = self.ends.get(&sheet) else { return false };
        match axis {
            Axis::Rows => *row >= at,
            Axis::Cols => *col >= at,
        }
    }

    /// Whether the formula at `k` is evaluated on every recalc (its references aren't known
    /// statically: INDIRECT, OFFSET, tables, unresolvable names). The tests read it.
    #[cfg(test)]
    pub(crate) fn is_dynamic(&self, k: Key) -> bool {
        self.dynamic.contains(&k)
    }

    /// Formulas that read cell `c` of `sheet`.
    pub fn dependents(&self, sheet: usize, c: CellRef, out: &mut Vec<Key>) {
        if let Some(v) = self.cell_deps.get(&(sheet, c.col)).and_then(|rows| rows.get(&c.row)) {
            out.extend(v.iter().copied());
        }
        if let Some(v) = self.col_deps.get(&(sheet, c.col)) {
            v.query(c.row, c.row, &mut |k| out.push(*k));
        }
        if let Some(v) = self.wide_deps.get(&sheet) {
            v.query(c.row, c.row, &mut |(c0, c1, k)| {
                if *c0 <= c.col && c.col <= *c1 {
                    out.push(*k);
                }
            });
        }
    }

    /// [`Graph::dependents`] leaving out the formulas whose range reads an earlier call with the
    /// same `taken` already listed. A walk over many changed cells that a few broad ranges cover
    /// then lists those formulas once, instead of once per cell (which squared the work). The
    /// graph must not change while `taken` is in use.
    pub(super) fn dependents_untaken(&self, sheet: usize, c: CellRef, taken: &mut Taken, out: &mut Vec<Key>) {
        if let Some(v) = self.cell_deps.get(&(sheet, c.col)).and_then(|rows| rows.get(&c.row)) {
            out.extend(v.iter().copied());
        }
        if let Some(v) = self.col_deps.get(&(sheet, c.col)) {
            v.query_untaken(c.row, c.row, taken.cols.entry((sheet, c.col)).or_default(), &mut |k| {
                out.push(*k);
                true
            });
        }
        if let Some(v) = self.wide_deps.get(&sheet) {
            // A wide entry is taken once it covers the cell's column too.
            v.query_untaken(c.row, c.row, taken.wide.entry(sheet).or_default(), &mut |(c0, c1, k)| {
                let hit = *c0 <= c.col && c.col <= *c1;
                if hit {
                    out.push(*k);
                }
                hit
            });
        }
    }

    /// Formulas that read any cell of `range` (a formula can be listed more than once).
    pub fn dependents_of_range(&self, sheet: usize, range: RangeRef, out: &mut Vec<Key>) {
        self.dependents_of_range_with(sheet, range, &mut |k| out.push(k));
    }

    /// [`Graph::dependents_of_range`] feeding a sink instead of collecting: a line's plan carries
    /// each key into its sheet's list as it comes, without an intermediate list of every hit.
    pub(super) fn dependents_of_range_with(&self, sheet: usize, range: RangeRef, out: &mut dyn FnMut(Key)) {
        let (r0, r1) = (range.start.row, range.end.row);
        // Single-cell precedents live under their column and row: a narrow range reads only its
        // columns, and a column-wide range over the whole sheet reads only the columns that exist.
        if (range.width() as usize) <= self.cell_deps.len() {
            for col in range.start.col..=range.end.col {
                if let Some(rows) = self.cell_deps.get(&(sheet, col)) {
                    for (_, v) in rows.range(r0, r1) {
                        note_entry();
                        v.iter().copied().for_each(&mut *out);
                    }
                }
            }
        } else {
            for ((s, col), rows) in &self.cell_deps {
                if *s == sheet && range.start.col <= *col && *col <= range.end.col {
                    for (_, v) in rows.range(r0, r1) {
                        note_entry();
                        v.iter().copied().for_each(&mut *out);
                    }
                }
            }
        }
        if (range.width() as usize) <= self.col_deps.len() {
            for col in range.start.col..=range.end.col {
                if let Some(v) = self.col_deps.get(&(sheet, col)) {
                    v.query(r0, r1, &mut |k| out(*k));
                }
            }
        } else {
            for ((s, col), v) in &self.col_deps {
                if *s == sheet && range.start.col <= *col && *col <= range.end.col {
                    v.query(r0, r1, &mut |k| out(*k));
                }
            }
        }
        if let Some(v) = self.wide_deps.get(&sheet) {
            v.query(r0, r1, &mut |(c0, c1, k)| {
                if *c0 <= range.end.col && range.start.col <= *c1 {
                    out(*k);
                }
            });
        }
    }

    /// Precedent areas of a formula cell (for Trace Precedents).
    pub fn precedents_of(&self, k: Key) -> Vec<Area> {
        self.nodes.get(&k).map(|n| n.areas.to_vec()).unwrap_or_default()
    }
}

/// A structural edit as the graph follows it (see [`Calc::restructure`](super::Calc::restructure)).
#[derive(Clone, Debug)]
pub(super) enum Shift {
    /// Line areas of `axis` on `sheet`, applied in the order listed: `count` lines inserted
    /// before `at`, or deleted from it. A multi-area delete lists its areas from the last line to
    /// the first, the order the command applies them in, so each `at` is read in the coordinates
    /// the area before it left.
    Lines { sheet: usize, axis: Axis, areas: Vec<(u32, u32)>, insert: bool },
    /// `count` columns of `sheet` taken from `from` and laid down at `to`: the columns between
    /// them shift by the block's width, the way a move-columns command permutes the sheet.
    Block { sheet: usize, from: u32, count: u32, to: u32 },
    /// Sheets re-indexed: entry `i` is where old sheet `i` went, `None` when the sheet went away.
    Sheets(Vec<Option<usize>>),
}

/// What [`Graph::restructure`] found: the formulas whose precedents the patch cannot read off
/// their old areas — they are resolved again from the workbook — and those the edit can change the
/// value of. Everything that reads either is recalculated as well.
#[derive(Clone, Debug, Default)]
pub(super) struct Moved {
    pub(super) rederive: Vec<Key>,
    pub(super) eval: Vec<Key>,
}

/// What moving the graph's nodes and their precedent areas produced: the formulas to resolve
/// again or evaluate, the keys gone with their line, the edited sheet's furthest new end, and the
/// re-indexed ends of a sheet map.
type RestructuredNodes = (Moved, HashSet<Key>, Option<(u32, u32)>, Vec<(usize, RangeRef)>);

/// Where an old sheet index went under a [`Shift`].
fn map_sheet(shift: &Shift, sheet: usize) -> Option<usize> {
    match shift {
        Shift::Lines { .. } | Shift::Block { .. } => Some(sheet),
        // An index the map does not cover is left alone: the caller builds the map from the sheet
        // list it edited, so this is only the belt to the braces.
        Shift::Sheets(map) => map.get(sheet).copied().unwrap_or(Some(sheet)),
    }
}

/// Where one cell moved. `None` when its line was deleted.
fn map_cell(shift: &Shift, sheet: usize, c: CellRef) -> Option<CellRef> {
    match shift {
        Shift::Lines { sheet: edited, axis, areas, insert } if *edited == sheet => match axis {
            Axis::Rows => map_lines(c.row, areas, *insert, MAX_ROWS).map(|row| CellRef { row, ..c }),
            Axis::Cols => map_lines(c.col, areas, *insert, MAX_COLS).map(|col| CellRef { col, ..c }),
        },
        Shift::Block { sheet: edited, from, count, to } if *edited == sheet => Some(CellRef { col: map_block(c.col, *from, *count, *to), ..c }),
        _ => Some(c),
    }
}

/// Where a line goes through line `areas` in order.
fn map_lines(mut v: u32, areas: &[(u32, u32)], insert: bool, max: u32) -> Option<u32> {
    for &(at, count) in areas {
        v = map_index(v, at, count, insert, max)?;
    }
    Some(v)
}

/// Where a span goes through line `areas` in order; `None` once one of them deletes it whole.
fn map_spans(mut lo: u32, mut hi: u32, areas: &[(u32, u32)], insert: bool, max: u32) -> Option<(u32, u32)> {
    for &(at, count) in areas {
        let (moved_lo, moved_hi) = map_span(lo, hi, at, count, insert, max)?;
        lo = moved_lo;
        hi = moved_hi;
    }
    Some((lo, hi))
}

/// [`map_spans`] and whether the span gained or lost lines on the way: each area is read in the
/// coordinates the part of the span that reached it has, so a range that grew over one area and
/// shrank over the next is read as the reference was.
fn map_span_areas(mut lo: u32, mut hi: u32, areas: &[(u32, u32)], insert: bool, max: u32) -> Option<(u32, u32, bool)> {
    let mut changed = false;
    for &(at, count) in areas {
        changed |= if insert { lo < at && hi >= at } else { lo < at.saturating_add(count) && hi >= at };
        let (moved_lo, moved_hi) = map_span(lo, hi, at, count, insert, max)?;
        lo = moved_lo;
        hi = moved_hi;
    }
    Some((lo, hi, changed))
}

/// Where a column goes when `count` columns from `from` are laid down at `to`.
#[inline(always)]
pub(super) fn map_block(v: u32, from: u32, count: u32, to: u32) -> u32 {
    let end = from.saturating_add(count);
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

/// Where a column span goes under a block move: a span wholly in the moved block, in the columns
/// it displaced, or outside the window maps. One that crosses a boundary between those is not a
/// span any more (the reference rewrite clamps it), so it is resolved from the workbook (`None`)
/// rather than guessed.
#[inline(always)]
fn map_block_span(lo: u32, hi: u32, from: u32, count: u32, to: u32) -> Option<(u32, u32)> {
    let end = from.saturating_add(count);
    let far = from.max(to).saturating_add(count);
    if lo >= from && hi < end {
        Some((to + (lo - from), to + (hi - from)))
    } else if to > from && lo >= end && hi < to.saturating_add(count) {
        Some((lo - count, hi - count))
    } else if to < from && lo >= to && hi < from {
        Some((lo + count, hi + count))
    } else if hi < from.min(to) || lo >= far {
        Some((lo, hi))
    } else {
        None
    }
}

/// One precedent area after the edit, or `None` when the patch cannot place it: the lines it read
/// were deleted whole (the reference became `#REF!`) or pushed off the sheet, or a column move
/// carried it across the edge of the block, where the reference rewrite clamps rather than moves.
fn map_area(shift: &Shift, area: Area) -> Option<(Area, bool)> {
    let sheet = map_sheet(shift, area.sheet)?;
    let range = area.range;
    match shift {
        Shift::Lines { sheet: edited, axis, areas, insert } if *edited == area.sheet => {
            let (lo, hi) = match axis {
                Axis::Rows => (range.start.row, range.end.row),
                Axis::Cols => (range.start.col, range.end.col),
            };
            let max = match axis {
                Axis::Rows => MAX_ROWS,
                Axis::Cols => MAX_COLS,
            };
            let (lo, hi, changed) = map_span_areas(lo, hi, areas, *insert, max)?;
            let moved = match axis {
                Axis::Rows => RangeRef { start: CellRef { row: lo, col: range.start.col }, end: CellRef { row: hi, col: range.end.col } },
                Axis::Cols => RangeRef { start: CellRef { row: range.start.row, col: lo }, end: CellRef { row: range.end.row, col: hi } },
            };
            Some((Area { sheet, range: moved }, changed))
        }
        Shift::Block { sheet: edited, from, count, to } if *edited == area.sheet => {
            let (lo, hi) = map_block_span(range.start.col, range.end.col, *from, *count, *to)?;
            let moved = RangeRef { start: CellRef { col: lo, ..range.start }, end: CellRef { col: hi, ..range.end } };
            Some((Area { sheet, range: moved }, false))
        }
        _ => Some((Area { sheet, range }, false)),
    }
}

/// Whether a key moves or goes away under the shift: the nodes and index entries outside the
/// edited lines or columns keep their key and are left where they are.
fn key_changes(shift: &Shift, k: Key) -> bool {
    match map_sheet(shift, k.0) {
        None => true,
        Some(sheet) => match map_cell(shift, k.0, k.1) {
            None => true,
            Some(cell) => sheet != k.0 || cell != k.1,
        },
    }
}

/// Maps one precedent area through a row line edit of `edited`: a range on that sheet moves its
/// rows through `areas` (columns stay), another sheet keeps its area. `Some(changed)` when the
/// area stays (whether the edit can change its value), `None` when a deleted area removed the
/// whole range. Also raises the furthest end the patch leaves on the edited sheet.
#[inline]
fn map_row_line_area(area: &mut Area, edited: usize, areas: &[(u32, u32)], insert: bool, edited_end: &mut Option<(u32, u32)>) -> Option<bool> {
    if area.sheet != edited {
        return Some(false);
    }
    let (start, end) = (area.range.start.row, area.range.end.row);
    let (lo, hi, changed) = if start == end {
        // A single-cell precedent moves with its row (or goes with a deleted one) and its value
        // never changes for the edit itself.
        let row = map_lines(start, areas, insert, MAX_ROWS)?;
        (row, row, false)
    } else {
        map_span_areas(start, end, areas, insert, MAX_ROWS)?
    };
    area.range.start.row = lo;
    area.range.end.row = hi;
    let slot = edited_end.get_or_insert((0, 0));
    slot.0 = slot.0.max(hi);
    slot.1 = slot.1.max(area.range.end.col);
    Some(changed)
}

/// Where the row of a single-cell precedent moved; the column axis and other sheets leave it alone.
fn map_row(shift: &Shift, sheet: usize, row: u32) -> Option<u32> {
    match shift {
        Shift::Lines { sheet: edited, axis: Axis::Rows, areas, insert } if *edited == sheet => map_lines(row, areas, *insert, MAX_ROWS),
        _ => Some(row),
    }
}

/// Where the column of a range index moved; the row axis leaves it alone.
fn map_col(shift: &Shift, sheet: usize, col: u32) -> Option<u32> {
    match shift {
        Shift::Lines { sheet: edited, axis: Axis::Cols, areas, insert } if *edited == sheet => map_lines(col, areas, *insert, MAX_COLS),
        Shift::Block { sheet: edited, from, count, to } if *edited == sheet => Some(map_block(col, *from, *count, *to)),
        _ => Some(col),
    }
}

/// Where an interval on `axis` of a range index on `sheet` moved; an axis the edit does not touch
/// (or another sheet) keeps it.
fn map_interval(shift: &Shift, sheet: usize, axis: Axis, lo: u32, hi: u32) -> Option<(u32, u32)> {
    match shift {
        Shift::Lines { sheet: edited, axis: edited_axis, areas, insert } if *edited == sheet && *edited_axis == axis => {
            let max = match axis {
                Axis::Rows => MAX_ROWS,
                Axis::Cols => MAX_COLS,
            };
            map_spans(lo, hi, areas, *insert, max)
        }
        Shift::Block { sheet: edited, from, count, to } if *edited == sheet && axis == Axis::Cols => map_block_span(lo, hi, *from, *count, *to),
        _ => Some((lo, hi)),
    }
}

/// Takes out the entries of a map whose key `take` accepts, leaving the rest in place.
fn take_where<K, V>(map: &mut HashMap<K, V>, mut take: impl FnMut(&K) -> bool) -> Vec<(K, V)>
where
    K: Copy + Eq + std::hash::Hash,
{
    map.extract_if(|k, _| take(k)).collect()
}

/// Moves one index set's dependent keys with the edit and drops the ones resolved again. A set
/// whose entries all keep their key is left alone; `scratch` is reused across sets so a shift does
/// not allocate a list per cell.
fn remap_set(set: &mut HashSet<Key>, shift: &Shift, dropped: &HashSet<Key>, scratch: &mut Vec<Key>) {
    let drop_any = !dropped.is_empty();
    if !set.iter().any(|k| (drop_any && dropped.contains(k)) || key_changes(shift, *k)) {
        return;
    }
    scratch.clear();
    scratch.extend(set.drain());
    for &k in scratch.iter() {
        if drop_any && dropped.contains(&k) {
            continue;
        }
        if let Some(k) = map_key(shift, k) {
            set.insert(k);
        }
    }
}

/// [`remap_set`] for a block column move with no key dropped: a dependent moves iff it sits on
/// the edited sheet and its formula's column maps to another one. No sheet lookup, hash lookup or
/// shift dispatch per key.
fn remap_set_block(set: &mut HashSet<Key>, edited: usize, block: &Block, mapped: &[u32], scratch: &mut Vec<Key>) {
    let mapped_key = |k: Key| -> Option<Key> {
        if k.0 != edited {
            return None;
        }
        let col = k.1.col;
        if col < block.lo || col >= block.far {
            return None;
        }
        Some((k.0, CellRef { col: mapped[(col - block.lo) as usize], ..k.1 }))
    };
    if set.len() == 1 {
        if let Some(&k) = set.iter().next()
            && let Some(moved) = mapped_key(k)
        {
            set.clear();
            set.insert(moved);
        }
        return;
    }
    if set.is_empty() {
        return;
    }
    scratch.clear();
    let mut changed = false;
    for &k in set.iter() {
        if let Some(moved) = mapped_key(k) {
            changed = true;
            scratch.push(moved);
            continue;
        }
        scratch.push(k);
    }
    if !changed {
        return;
    }
    set.clear();
    set.extend(scratch.iter().copied());
}

impl Graph {
    /// Follows a structural edit the workbook has already taken: every node key and precedent area
    /// moves the way the cells and the rewritten formulas moved, so the graph is not resolved again
    /// from every formula. The reverse index moves in place — its keys and intervals shift, its
    /// entries are not rebuilt from the areas — and only the edited sheet is walked.
    ///
    /// The mapping is the same [`map_index`]/[`map_span`] pair `adjust` rewrites references with,
    /// so a shifted formula reads exactly the cells its data moved to and keeps its value. What the
    /// edit can change is reported in [`Moved`]: a range that gained or lost lines, an area taken
    /// with the deleted ones, a formula that has to be resolved again.
    pub(super) fn restructure(&mut self, shift: &Shift) -> Moved {
        // The furthest precedent ends the patch leaves behind, applied once both node loops are done.
        // A line or column edit leaves every other sheet's areas where they were, so only the
        // edited sheet's highest new end is kept (`edited_end`); a sheet map re-indexes them all.
        let sheets_shift = matches!(shift, Shift::Sheets(_));
        let edited = match shift {
            Shift::Lines { sheet, .. } | Shift::Block { sheet, .. } => Some(*sheet),
            Shift::Sheets(_) => None,
        };
        let prof = std::env::var_os("GRIDCRAFT_PROFILE").is_some();
        let tp = prof.then(prof_now);
        let (mut moved, dropped, edited_end, ends) = self.restructure_nodes(shift, sheets_shift, edited);
        if prof && let Some(tp) = tp {
            eprintln!("    graph patch: nodes {:.2} ms", prof_now() - tp);
        }
        if sheets_shift {
            self.apply_ends(shift, ends);
        } else if let (Some(sheet), Some((row, col))) = (edited, edited_end) {
            let slot = self.ends.entry(sheet).or_insert((0, 0));
            slot.0 = slot.0.max(row);
            slot.1 = slot.1.max(col);
        }

        // Cell precedents: the column and row keys move with their cell, the dependent keys with
        // their formulas.
        let mut scratch: Vec<Key> = Vec::new();
        let tp = prof.then(prof_now);
        self.restructure_cell_deps(shift, &dropped, &mut scratch);
        if prof && let Some(tp) = tp {
            eprintln!("    graph patch: cell deps {:.2} ms", prof_now() - tp);
        }

        // Column intervals: a column key moves only on a column edit; the rows of every interval
        // and every dependent on the edited sheet move either way.
        let tp = prof.then(prof_now);
        let moving = take_where(&mut self.col_deps, |k| match shift {
            Shift::Lines { sheet, axis: Axis::Cols, .. } | Shift::Block { sheet, .. } => k.0 == *sheet,
            Shift::Sheets(_) => true,
            _ => false,
        });
        for ((sheet, _), intervals) in self.col_deps.iter_mut() {
            let sheet = *sheet;
            intervals.remap(|r0, r1, k| {
                if dropped.contains(&k) {
                    return None;
                }
                let (r0, r1) = map_interval(shift, sheet, Axis::Rows, r0, r1)?;
                Some((r0, r1, map_key(shift, k)?))
            });
        }
        for ((sheet, col), mut intervals) in moving {
            let Some(new_sheet) = map_sheet(shift, sheet) else { continue };
            let Some(new_col) = map_col(shift, sheet, col) else { continue };
            intervals.remap(|r0, r1, k| {
                if dropped.contains(&k) {
                    return None;
                }
                let (r0, r1) = map_interval(shift, sheet, Axis::Rows, r0, r1)?;
                Some((r0, r1, map_key(shift, k)?))
            });
            if !intervals.is_empty() {
                self.col_deps.insert((new_sheet, new_col), intervals);
            }
        }

        // Wide ranges: the sheet moves under a sheet map, the rows and the columns of the entry
        // move on the matching line edit, and the dependent moves with its formula.
        let moving = take_where(&mut self.wide_deps, |_| matches!(shift, Shift::Sheets(_)));
        for (sheet, intervals) in self.wide_deps.iter_mut() {
            let sheet = *sheet;
            intervals.remap(|r0, r1, (c0, c1, k)| {
                if dropped.contains(&k) {
                    return None;
                }
                let (r0, r1) = map_interval(shift, sheet, Axis::Rows, r0, r1)?;
                let (c0, c1) = map_interval(shift, sheet, Axis::Cols, c0, c1)?;
                Some((r0, r1, (c0, c1, map_key(shift, k)?)))
            });
        }
        for (sheet, mut intervals) in moving {
            let Some(new_sheet) = map_sheet(shift, sheet) else { continue };
            intervals.remap(|r0, r1, (c0, c1, k)| {
                if dropped.contains(&k) {
                    return None;
                }
                let (r0, r1) = map_interval(shift, sheet, Axis::Rows, r0, r1)?;
                let (c0, c1) = map_interval(shift, sheet, Axis::Cols, c0, c1)?;
                Some((r0, r1, (c0, c1, map_key(shift, k)?)))
            });
            if !intervals.is_empty() {
                self.wide_deps.insert(new_sheet, intervals);
            }
        }

        if prof && let Some(tp) = tp {
            eprintln!("    graph patch: col/wide deps {:.2} ms", prof_now() - tp);
        }
        // Formulas with references only known while evaluating keep moving with their cells.
        let tp = prof.then(prof_now);
        let dynamic = std::mem::take(&mut self.dynamic);
        for k in dynamic {
            if dropped.contains(&k) {
                continue;
            }
            if let Some(k) = map_key(shift, k) {
                self.dynamic.insert(k);
            }
        }
        // A position-dependent formula holds no area that moves, Yet its value changes when the
        // edit moves its own cell: carry the keys with the sheet and recalculate the ones the
        // shift put on a new seat.
        let positioned = std::mem::take(&mut self.positioned);
        for k in positioned {
            if dropped.contains(&k) {
                continue;
            }
            if let Some(mapped) = map_key(shift, k) {
                if mapped != k {
                    moved.eval.push(mapped);
                }
                self.positioned.insert(mapped);
            }
        }

        // Every interval touched by the shift may hold pending insertions now, so let the settle
        // merge them and drop the indexes left empty.
        self.col_deps.retain(|_, v| !v.is_empty());
        self.wide_deps.retain(|_, v| !v.is_empty());
        if self.col_deps.is_empty() {
            self.unsettled_cols.clear();
        } else {
            self.unsettled_cols = self.col_deps.keys().copied().collect();
        }
        if self.wide_deps.is_empty() {
            self.unsettled_wide.clear();
        } else {
            self.unsettled_wide = self.wide_deps.keys().copied().collect();
        }
        self.settle();
        if prof && let Some(tp) = tp {
            eprintln!("    graph patch: dynamic/settle {:.2} ms", prof_now() - tp);
        }
        moved
    }

    /// Moves the graph nodes and their precedent areas for `shift`: a line edit moves one sheet's
    /// cells, a sheet map re-indexes them all, and a block column move has its own path. A key the
    /// edit does not move stays where it is (its areas are mapped below if it reads the edited
    /// sheet); only the keys the edit snaps to a new seat are taken out.
    fn restructure_nodes(&mut self, shift: &Shift, sheets_shift: bool, edited: Option<usize>) -> RestructuredNodes {
        let mut moved = Moved::default();
        let mut dropped: HashSet<Key> = HashSet::default();
        let mut ends: Vec<(usize, RangeRef)> = Vec::new();
        let mut edited_end: Option<(u32, u32)> = None;
        if let Shift::Block { sheet, from, count, to } = *shift {
            let end = self.restructure_block_nodes(sheet, from, count, to, &mut moved, &mut dropped);
            return (moved, dropped, end, ends);
        }
        if let Shift::Lines { sheet: edited, axis: Axis::Rows, areas, insert } = shift {
            let end = self.restructure_row_line_nodes(*edited, areas, *insert, &mut moved, &mut dropped);
            return (moved, dropped, end, ends);
        }
        let moving: Vec<(Key, Node)> = match shift {
            Shift::Lines { .. } => self.nodes.take_where(|k| key_changes(shift, k)),
            Shift::Sheets(_) => std::mem::take(&mut self.nodes).into_entries(),
            Shift::Block { .. } => Vec::new(),
        };
        // The moved nodes wait out the second loop so their new keys are not mapped twice.
        let mut remapped: Vec<(Key, Node)> = Vec::with_capacity(moving.len());
        for (k, node) in moving {
            let Some(sheet) = map_sheet(shift, k.0) else {
                dropped.insert(k);
                continue;
            };
            let Some(cell) = map_cell(shift, k.0, k.1) else {
                dropped.insert(k);
                continue;
            };
            let key = (sheet, cell);
            let mut node = node;
            let mut again = false;
            let mut eval = false;
            node.areas.retain_mut(|area| match map_area(shift, *area) {
                Some((mapped, changed)) => {
                    if sheets_shift {
                        ends.push((mapped.sheet, mapped.range));
                    } else if Some(mapped.sheet) == edited {
                        let slot = edited_end.get_or_insert((0, 0));
                        slot.0 = slot.0.max(mapped.range.end.row);
                        slot.1 = slot.1.max(mapped.range.end.col);
                    }
                    *area = mapped;
                    eval |= changed;
                    true
                }
                None => {
                    again = true;
                    false
                }
            });
            if again {
                dropped.insert(k);
                moved.rederive.push(key);
                continue;
            }
            if eval {
                moved.eval.push(key);
            }
            remapped.push((key, node));
        }

        // A node whose key stayed (on this sheet or another) can still read the edited sheet: its
        // areas move. One whose area the patch cannot place is taken out of the graph and resolved
        // again from the workbook; its index still holds the old coordinates here, so the removal
        // is exact, and the resolution inserts it anew under the same key. The areas are only
        // mapped in place when every one is placeable, so the removal reads the old ones.
        if let Some(edited) = edited {
            let mut again: Vec<Key> = Vec::new();
            self.nodes.for_each_mut(|k, node| {
                if !node.areas.iter().any(|area| area.sheet == edited) {
                    return;
                }
                if node.areas.iter().any(|area| area.sheet == edited && map_area(shift, *area).is_none()) {
                    again.push(k);
                    return;
                }
                let mut eval = false;
                for area in node.areas.iter_mut() {
                    if area.sheet != edited {
                        continue;
                    }
                    if let Some((mapped, changed)) = map_area(shift, *area) {
                        if sheets_shift {
                            ends.push((mapped.sheet, mapped.range));
                        } else if mapped.sheet == edited {
                            let slot = edited_end.get_or_insert((0, 0));
                            slot.0 = slot.0.max(mapped.range.end.row);
                            slot.1 = slot.1.max(mapped.range.end.col);
                        }
                        *area = mapped;
                        eval |= changed;
                    }
                }
                if eval {
                    moved.eval.push(k);
                }
            });
            for k in again {
                self.remove(k);
                moved.rederive.push(k);
            }
        }
        for (key, node) in remapped {
            self.nodes.insert(key, node);
        }
        (moved, dropped, edited_end, ends)
    }

    /// [`Graph::restructure_nodes`] for a row line edit of `edited`: rows below an area move to
    /// their new row, so the edited sheet's chunked rows are walked once in order and each
    /// surviving row's `RowCols` moves whole to its mapped row; nodes' precedent areas are mapped
    /// in place through the row span rule. A node whose area is deleted whole goes back for
    /// resolution under its new key and its old key joins `dropped`; a row deleted with its lines
    /// drops its nodes. Nodes on other sheets keep their rows and map only the areas that read the
    /// edited sheet, through the same pre-check the generic loop uses.
    fn restructure_row_line_nodes(
        &mut self,
        edited: usize,
        areas: &[(u32, u32)],
        insert: bool,
        moved: &mut Moved,
        dropped: &mut HashSet<Key>,
    ) -> Option<(u32, u32)> {
        let mut edited_end: Option<(u32, u32)> = None;
        let mut removed = 0usize;
        if let Some(sheet_rows) = self.nodes.sheets.get_mut(edited) {
            let old = std::mem::take(sheet_rows);
            let mut out = SheetRows::default();
            let mut bad_cols: Vec<u32> = Vec::new();
            for (chunk_at, chunk) in old.chunks.into_iter().enumerate() {
                let Some(chunk) = chunk else { continue };
                for (offset, mut cols) in chunk.into_vec().into_iter().enumerate() {
                    if cols.is_empty() {
                        continue;
                    }
                    let old_row = (chunk_at * ROW_CHUNK + offset) as u32;
                    let Some(new_row) = map_lines(old_row, areas, insert, MAX_ROWS) else {
                        for &(col, _) in cols.iter() {
                            dropped.insert((edited, CellRef::new(old_row, col)));
                        }
                        removed += cols.len();
                        continue;
                    };
                    #[cfg(test)]
                    note_row_line_row();
                    bad_cols.clear();
                    let n = cols.len();
                    for i in 0..n {
                        let col = cols[i].0;
                        let node = &mut cols[i].1;
                        let mut again = false;
                        let mut eval = false;
                        node.areas.retain_mut(|area| match map_row_line_area(area, edited, areas, insert, &mut edited_end) {
                            Some(changed) => {
                                eval |= changed;
                                true
                            }
                            None => {
                                again = true;
                                false
                            }
                        });
                        if again {
                            dropped.insert((edited, CellRef::new(old_row, col)));
                            moved.rederive.push((edited, CellRef::new(new_row, col)));
                            bad_cols.push(col);
                        } else if eval {
                            moved.eval.push((edited, CellRef::new(new_row, col)));
                        }
                    }
                    if !bad_cols.is_empty() {
                        for col in bad_cols.iter() {
                            cols.remove_col(*col);
                        }
                        removed += bad_cols.len();
                        if cols.is_empty() {
                            continue;
                        }
                    }
                    let dst = out.slot(new_row);
                    *dst = cols;
                }
            }
            *sheet_rows = out;
        }
        self.nodes.len -= removed;
        // Nodes on the other sheets keep their rows; only an area reading the edited sheet moves.
        let mut again: Vec<Key> = Vec::new();
        for (sheet, rows) in self.nodes.sheets.iter_mut().enumerate() {
            if sheet == edited {
                continue;
            }
            for (row, cols) in rows.rows_mut() {
                for (col, node) in cols.iter_mut() {
                    if !node.areas.iter().any(|area| area.sheet == edited) {
                        continue;
                    }
                    let bad = node.areas.iter().any(|area| {
                        area.sheet == edited && map_span_areas(area.range.start.row, area.range.end.row, areas, insert, MAX_ROWS).is_none()
                    });
                    let key = (sheet, CellRef::new(row, *col));
                    if bad {
                        again.push(key);
                        continue;
                    }
                    let mut eval = false;
                    for area in node.areas.iter_mut() {
                        if let Some(changed) = map_row_line_area(area, edited, areas, insert, &mut edited_end) {
                            eval |= changed;
                        }
                    }
                    if eval {
                        moved.eval.push(key);
                    }
                }
            }
        }
        for k in again {
            self.remove(k);
            moved.rederive.push(k);
        }
        edited_end
    }

    /// [`Graph::restructure_nodes`] for a block column move: the columns of one sheet permute and
    /// the rows stay where they are. The node index is grouped by row, so the patch walks the
    /// edited sheet's rows once: a moved formula's column is re-assigned in its row's list (no
    /// hash entry leaves or re-enters the table), a formula outside the window that reads the
    /// moved columns has its precedent areas mapped on the spot, and only formulas the patch
    /// cannot place go back for resolution.
    fn restructure_block_nodes(
        &mut self,
        edited_sheet: usize,
        from: u32,
        count: u32,
        to: u32,
        moved: &mut Moved,
        dropped: &mut HashSet<Key>,
    ) -> Option<(u32, u32)> {
        let block = Block::new(from, count, to);
        let split_col = if to > from { block.end } else { block.from };
        let mapped: Arc<[u32]> = (block.lo..block.far).map(|col| block.col_mapped(col)).collect::<Vec<_>>().into();
        let total_nodes = self.nodes.len;
        let mut patch = BlockPatchOut::new();
        let mut parallel_chunks = 0usize;
        {
            let rows = self.nodes.sheets.get_mut(edited_sheet)?;
            #[cfg(not(target_arch = "wasm32"))]
            if total_nodes >= BLOCK_PARALLEL_MIN_NODES && rows.chunks.len() > 1 {
                enum ChunkMsg {
                    Done(BlockChunkDone),
                    Panic(Box<dyn std::any::Any + Send>),
                }
                let chunks = std::mem::take(&mut rows.chunks);
                let total_chunks = chunks.len();
                let workers = pool::workers().clamp(1, BLOCK_PATCH_WORKERS).min(total_chunks.max(1));
                let per = total_chunks.div_ceil(workers).max(1);
                let mut groups: Vec<BlockChunkGroup> = Vec::new();
                for (i, chunk) in chunks.into_iter().enumerate() {
                    if i % per == 0 {
                        groups.push((i, Vec::with_capacity(per)));
                    }
                    if let Some((_, group)) = groups.last_mut() {
                        group.push(chunk);
                    }
                }
                let jobs_len = groups.len();
                let (tx, rx) = std::sync::mpsc::channel::<ChunkMsg>();
                let mut jobs: Vec<Box<dyn FnOnce() + Send + 'static>> = Vec::with_capacity(jobs_len);
                for (origin, mut group) in groups {
                    let tx = tx.clone();
                    let mapped = Arc::clone(&mapped);
                    jobs.push(Box::new(move || {
                        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                            let mut out = BlockPatchOut::new();
                            patch_block_chunks(&mut group, origin, edited_sheet, block, split_col, &mapped, &mut out);
                            (group, out)
                        }));
                        let msg = match outcome {
                            Ok((group, out)) => ChunkMsg::Done((origin, group, out)),
                            Err(payload) => ChunkMsg::Panic(payload),
                        };
                        let _ = tx.send(msg);
                    }));
                }
                drop(tx);
                pool::run(jobs);
                let mut done: Vec<BlockChunkDone> = Vec::with_capacity(jobs_len);
                let mut panic = None;
                for _ in 0..jobs_len {
                    match rx.recv() {
                        Ok(ChunkMsg::Done(entry)) => done.push(entry),
                        Ok(ChunkMsg::Panic(payload)) => panic = Some(payload),
                        Err(_) => {}
                    }
                }
                if let Some(payload) = panic {
                    std::panic::resume_unwind(payload);
                }
                done.sort_by_key(|(origin, _, _)| *origin);
                let mut rebuilt: Vec<BlockChunk> = Vec::with_capacity(total_chunks);
                for (_, group, out) in done {
                    rebuilt.extend(group);
                    patch.rederive.extend(out.rederive);
                    patch.dropped.extend(out.dropped);
                    patch.again.extend(out.again);
                    patch.removed += out.removed;
                    patch.any_end |= out.any_end;
                    patch.end_row = patch.end_row.max(out.end_row);
                    patch.end_col = patch.end_col.max(out.end_col);
                }
                rows.chunks = rebuilt;
                parallel_chunks = total_chunks;
            }
            if parallel_chunks == 0 {
                patch_block_chunks(&mut rows.chunks, 0, edited_sheet, block, split_col, &mapped, &mut patch);
            }
        }
        #[cfg(test)]
        if parallel_chunks > 0 {
            BLOCK_PATCH_PARALLEL_CHUNKS.fetch_add(parallel_chunks, std::sync::atomic::Ordering::Relaxed);
        }
        if patch.removed > 0 {
            self.nodes.len -= patch.removed;
        }
        dropped.extend(patch.dropped);
        moved.rederive.extend(patch.rederive);
        for (k, areas) in patch.again {
            self.unindex(k, &areas);
            moved.rederive.push(k);
        }
        patch.any_end.then_some((patch.end_row, patch.end_col))
    }

    /// Moves the single-cell precedent index for `shift`: each column's row map is carried whole,
    /// and an entry whose column and row keep their seat only has its dependent sets remapped.
    fn restructure_cell_deps(&mut self, shift: &Shift, dropped: &HashSet<Key>, scratch: &mut Vec<Key>) {
        // A column move or a column line edit leaves every row where it is: a precedent column's
        // row map moves whole under its new column key and only the dependent keys inside its sets
        // move, so no row is mapped or re-inserted into a rebuilt map. The columns whose key changes
        // are taken out first, so the permutation cannot collide with one not yet moved.
        if let Shift::Block { sheet: edited_sheet, from, count, to } = *shift {
            // A column move permutes one sheet's columns: the row maps move whole with their
            // column, and each dependent key maps through the same block permutation. Without a
            // dropped key no set can empty, and the sets are remapped without a sheet or hash
            // lookup per key.
            let fast = dropped.is_empty();
            let block = Block::new(from, count, to);
            let mapped: Arc<[u32]> = (block.lo..block.far).map(|col| block.col_mapped(col)).collect::<Vec<_>>().into();
            let parallel = self.nodes.len >= BLOCK_PARALLEL_MIN_NODES;
            if fast {
                remap_block_maps(&mut self.cell_deps, edited_sheet, &block, &mapped, parallel, scratch);
            } else {
                let moving = take_where(&mut self.cell_deps, |&(sheet, col)| sheet == edited_sheet && block.col(col) != col);
                for rows in self.cell_deps.values_mut() {
                    rows.retain(|_, set| {
                        set.remap(shift, dropped, scratch);
                        !set.is_empty()
                    });
                }
                for ((sheet, col), mut rows) in moving {
                    rows.retain(|_, set| {
                        set.remap(shift, dropped, scratch);
                        !set.is_empty()
                    });
                    let new_col = block.col(col);
                    if !rows.is_empty() {
                        self.cell_deps.insert((sheet, new_col), rows);
                    }
                }
            }
            return;
        }
        if matches!(shift, Shift::Lines { axis: Axis::Cols, .. }) {
            let moving = take_where(&mut self.cell_deps, |&(sheet, col)| {
                map_sheet(shift, sheet).is_none() || map_col(shift, sheet, col).is_none_or(|moved| moved != col)
            });
            for rows in self.cell_deps.values_mut() {
                rows.retain(|_, set| {
                    set.remap(shift, dropped, scratch);
                    !set.is_empty()
                });
            }
            for ((sheet, col), mut rows) in moving {
                let (Some(new_sheet), Some(new_col)) = (map_sheet(shift, sheet), map_col(shift, sheet, col)) else { continue };
                rows.retain(|_, set| {
                    set.remap(shift, dropped, scratch);
                    !set.is_empty()
                });
                if !rows.is_empty() {
                    self.cell_deps.insert((new_sheet, new_col), rows);
                }
            }
            return;
        }
        if let Shift::Lines { sheet: edited, axis: Axis::Rows, areas, insert } = shift {
            // A row line edit moves the rows of each precedent column on the edited sheet
            // monotonically in place; every column's dependent sets follow the same row shift and
            // columns on other sheets keep their rows. No map is taken apart or re-inserted per row.
            let edited = *edited;
            for (&(sheet, _), rows) in self.cell_deps.iter_mut() {
                if sheet == edited {
                    rows.remap_row_lines(edited, areas, *insert, dropped, scratch);
                } else {
                    rows.retain(|_, set| {
                        if set.row_line_changes(edited, areas, *insert, dropped) {
                            set.remap_row_lines(edited, areas, *insert, dropped, scratch);
                        }
                        !set.is_empty()
                    });
                }
            }
            self.cell_deps.retain(|_, rows| !rows.is_empty());
            return;
        }
        let cell_deps = std::mem::take(&mut self.cell_deps);
        for ((sheet, col), rows) in cell_deps {
            let row_axis = matches!(shift, Shift::Lines { sheet: edited, axis: Axis::Rows, .. } if *edited == sheet);
            let same_column = map_sheet(shift, sheet) == Some(sheet) && map_col(shift, sheet, col) == Some(col) && !row_axis;
            if same_column {
                let mut rows = rows;
                rows.retain(|_, set| {
                    set.remap(shift, dropped, scratch);
                    !set.is_empty()
                });
                if !rows.is_empty() {
                    self.cell_deps.insert((sheet, col), rows);
                }
                continue;
            }
            let (Some(new_sheet), Some(new_col)) = (map_sheet(shift, sheet), map_col(shift, sheet, col)) else { continue };
            for (row, mut set) in rows {
                #[cfg(test)]
                note_cell_row();
                let Some(new_row) = map_row(shift, sheet, row) else { continue };
                set.remap(shift, dropped, scratch);
                if !set.is_empty() {
                    let target = self.cell_deps.entry((new_sheet, new_col)).or_default().slot(new_row);
                    for k in set.iter() {
                        target.insert(*k);
                    }
                }
            }
        }
    }
}

fn prof_now() -> f64 {
    if cfg!(target_arch = "wasm32") {
        return 0.0;
    }
    std::time::SystemTime::UNIX_EPOCH.elapsed().unwrap_or_default().as_secs_f64() * 1000.0
}

/// Where a key went under a [`Shift`]; `None` when its line or sheet was deleted.
pub(super) fn map_key(shift: &Shift, k: Key) -> Option<Key> {
    let sheet = map_sheet(shift, k.0)?;
    map_cell(shift, k.0, k.1).map(|c| (sheet, c))
}
