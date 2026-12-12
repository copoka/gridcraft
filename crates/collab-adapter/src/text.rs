//! The `Texts` path behind a cell or a range address.
//!
//! RFC-0020 keeps text lock-free: a [`TextOp`] names characters causally, so the relay sequences
//! it without a scope lock and the engine merges concurrent operations in any order and on a
//! repeat. A gridcraft text is the formula-bar string of one cell or the tab-separated block of a
//! range; the [`TextId`] is derived from the [`SheetKey`] and the address, so two replicas name
//! the same text without a table.
//!
//! [`TextStore`] is one replica's end of the contract: a map from text id to the engine's opaque
//! [`TextState`]. [`TextDraft`] is the authoring side: it remembers the ids this author inserted,
//! so a later edit deletes exactly those characters and a concurrent insertion inside the deleted
//! run survives.

use std::collections::BTreeMap;
use std::sync::{Mutex, MutexGuard};

use craft_live::{DocumentId, ElementId, ReplicaId, RgaEngine, TextEngine, TextError, TextId, TextOp, TextState, Texts};
use gridcraft_core::{CellRef, RangeRef};

use crate::SheetKey;

/// The address a text carries: one cell or a rectangular range on a sheet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TextAddress {
    Cell { sheet: SheetKey, at: CellRef },
    Range { sheet: SheetKey, range: RangeRef },
}

impl TextAddress {
    /// The contract id this address maps to. A cell and a range never share an id.
    pub fn text_id(&self) -> TextId {
        match self {
            TextAddress::Cell { sheet, at } => cell_text_id(*sheet, *at),
            TextAddress::Range { sheet, range } => range_text_id(*sheet, *range),
        }
    }

    /// Read a cell or range id back. `None` for an id this adapter does not name.
    pub fn parse(text: &TextId) -> Option<TextAddress> {
        let (kind, rest) = text.as_str().split_once('/')?;
        let (sheet, address) = rest.split_once('/')?;
        let sheet = SheetKey(sheet.parse().ok()?);
        match kind {
            "gridcraft:cell" => CellRef::parse(address).map(|at| TextAddress::Cell { sheet, at }),
            "gridcraft:range" => RangeRef::parse(address).map(|range| TextAddress::Range { sheet, range }),
            _ => None,
        }
    }
}

/// The stable id of one cell's text/formula.
pub fn cell_text_id(sheet: SheetKey, at: CellRef) -> TextId {
    TextId::new(format!("gridcraft:cell/{}/{}", sheet.0, at.a1()))
}

/// The stable id of one range's tab-separated block.
pub fn range_text_id(sheet: SheetKey, range: RangeRef) -> TextId {
    TextId::new(format!("gridcraft:range/{}/{}", sheet.0, range.a1()))
}

/// Read a text id back to the address it names.
pub fn parse_text_id(text: &TextId) -> Option<TextAddress> {
    TextAddress::parse(text)
}

/// One replica's `Texts` boundary: the shared engine behind a map from text id to its state.
///
/// The store is bound to a single document, the way a joined replica is. An operation for another
/// document is refused `Unknown`, never filed under this one. The engine already merges a repeated
/// operation idempotently, so the store keeps no second de-duplication set.
pub struct TextStore {
    engine: RgaEngine,
    document: DocumentId,
    texts: Mutex<BTreeMap<TextId, TextState>>,
}

impl TextStore {
    /// A store for `document`, with no texts yet. A caller creates a text before applying to it.
    pub fn new(document: impl Into<DocumentId>) -> TextStore {
        TextStore { engine: RgaEngine, document: document.into(), texts: Mutex::new(BTreeMap::new()) }
    }

    /// The document this replica is bound to.
    pub fn document(&self) -> &DocumentId {
        &self.document
    }

    fn guard(&self) -> MutexGuard<'_, BTreeMap<TextId, TextState>> {
        self.texts.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Create `text` if it is absent and return its current state.
    pub fn ensure(&self, text: &TextId) -> TextState {
        let empty = self.engine.empty();
        self.guard().entry(text.clone()).or_insert(empty).clone()
    }

    /// A copy of the state of `text`, if this replica has created it.
    pub fn snapshot(&self, text: &TextId) -> Option<TextState> {
        self.guard().get(text).cloned()
    }

    /// The reading of `text`, if this replica has created it.
    pub fn read(&self, text: &TextId) -> Option<String> {
        let state = self.snapshot(text)?;
        Some(self.engine.text(&state))
    }

    /// Merge one operation into a text that already exists.
    pub fn merge_op(&self, text: &TextId, op: &TextOp) -> Result<TextState, TextError> {
        let mut texts = self.guard();
        let current = texts.get(text).cloned().ok_or(TextError::Unknown)?;
        let next = self.engine.apply(&current, op);
        texts.insert(text.clone(), next.clone());
        Ok(next)
    }

    fn bind(&self, document: &DocumentId) -> Result<(), TextError> {
        if document == &self.document { Ok(()) } else { Err(TextError::Unknown) }
    }
}

impl Texts for TextStore {
    fn create(&self, document: &DocumentId, text: &TextId) -> Result<TextState, TextError> {
        self.bind(document)?;
        Ok(self.ensure(text))
    }

    fn apply(&self, document: &DocumentId, text: &TextId, op: &TextOp) -> Result<TextState, TextError> {
        self.bind(document)?;
        self.merge_op(text, op)
    }

    fn state(&self, document: &DocumentId, text: &TextId) -> Result<TextState, TextError> {
        self.bind(document)?;
        self.snapshot(text).ok_or(TextError::Unknown)
    }

    fn text(&self, document: &DocumentId, text: &TextId) -> Result<String, TextError> {
        self.bind(document)?;
        self.read(text).ok_or(TextError::Unknown)
    }
}

/// The authoring side of one text: the ids this replica inserted, in the order it inserted them.
///
/// An append chains after the previous character this draft wrote, and [`TextDraft::clear`]
/// tombstones exactly those characters. A character another replica inserted inside that run is
/// not named, so the engine keeps it.
pub struct TextDraft {
    text: TextId,
    replica: ReplicaId,
    next: u64,
    last: Option<ElementId>,
    visible: Vec<ElementId>,
}

impl TextDraft {
    /// A draft that authors into `text` under the relay-granted `replica`.
    pub fn new(text: TextId, replica: ReplicaId) -> TextDraft {
        TextDraft { text, replica, next: 0, last: None, visible: Vec::new() }
    }

    /// The text this draft writes.
    pub fn text(&self) -> &TextId {
        &self.text
    }

    /// The ids this draft inserted and has not cleared.
    pub fn visible(&self) -> &[ElementId] {
        &self.visible
    }

    /// Insert `text` after the last character this draft wrote, one [`TextOp`] per scalar.
    pub fn append(&mut self, text: &str) -> Vec<TextOp> {
        let mut ops = Vec::with_capacity(text.chars().count());
        for scalar in text.chars() {
            let id = ElementId { replica: self.replica, counter: self.next };
            self.next = self.next.saturating_add(1);
            ops.push(TextOp::Insert { id, after: self.last, text: scalar });
            self.last = Some(id);
            self.visible.push(id);
        }
        ops
    }

    /// Tombstone every character this draft inserted.
    pub fn clear(&mut self) -> Vec<TextOp> {
        let ops = self.visible.iter().map(|id| TextOp::Delete { id: *id }).collect();
        self.visible.clear();
        self.last = None;
        ops
    }

    /// Tombstone the draft's run and insert `text` in its place.
    pub fn replace(&mut self, text: &str) -> Vec<TextOp> {
        let mut ops = self.clear();
        ops.extend(self.append(text));
        ops
    }
}

#[cfg(test)]
mod tests {
    use super::{TextAddress, TextDraft, TextStore, cell_text_id, parse_text_id, range_text_id};
    use craft_live::{DocumentId, ReplicaId, TextId, TextOp, Texts};
    use gridcraft_core::{CellRef, RangeRef};

    use crate::SheetKey;

    fn at(a1: &str) -> CellRef {
        CellRef::parse(a1).expect("a cell address")
    }

    #[test]
    fn a_cell_and_a_range_have_stable_distinct_ids() {
        let cell = cell_text_id(SheetKey(2), at("B7"));
        assert_eq!(cell.as_str(), "gridcraft:cell/2/B7");
        assert_eq!(parse_text_id(&cell), Some(TextAddress::Cell { sheet: SheetKey(2), at: at("B7") }));

        let range = range_text_id(SheetKey(2), RangeRef::parse("B7:C9").expect("a range address"));
        assert_eq!(range.as_str(), "gridcraft:range/2/B7:C9");
        assert_eq!(parse_text_id(&range), Some(TextAddress::Range { sheet: SheetKey(2), range: RangeRef::parse("B7:C9").expect("a range") }));
        assert_ne!(cell, range);
        assert_eq!(parse_text_id(&TextId::new("gridcraft:sheet/2/A1")), None);
    }

    #[test]
    fn two_stores_merge_the_same_operations_in_any_order_without_duplicates() {
        let document = DocumentId::new("book");
        let text = cell_text_id(SheetKey(0), at("A1"));
        let left_store = TextStore::new(document.clone());
        let right_store = TextStore::new(document.clone());
        left_store.create(&document, &text).expect("the left text exists");
        right_store.create(&document, &text).expect("the right text exists");

        let mut left = TextDraft::new(text.clone(), ReplicaId(1));
        let mut right = TextDraft::new(text.clone(), ReplicaId(2));
        let left_ops = left.append("abc");
        let right_ops = right.append("XY");

        for op in left_ops.iter().chain(right_ops.iter()) {
            left_store.apply(&document, &text, op).expect("the left store merges");
        }
        for op in right_ops.iter().rev().chain(left_ops.iter().rev()) {
            right_store.apply(&document, &text, op).expect("the right store merges");
        }
        assert_eq!(left_store.text(&document, &text), right_store.text(&document, &text), "the engine is order-independent");

        // A replay of the same operations changes nothing.
        for op in left_ops.iter().chain(right_ops.iter()) {
            left_store.apply(&document, &text, op).expect("a replay is accepted");
        }
        assert_eq!(left_store.text(&document, &text), right_store.text(&document, &text), "a repeat is idempotent");
    }

    #[test]
    fn a_clear_tombstones_only_the_drafts_own_run() {
        let document = DocumentId::new("book");
        let text = cell_text_id(SheetKey(0), at("A1"));
        let store = TextStore::new(document.clone());
        store.create(&document, &text).expect("the text exists");
        let mut draft = TextDraft::new(text.clone(), ReplicaId(1));
        for op in draft.append("hello") {
            store.apply(&document, &text, &op).expect("merged");
        }
        for op in draft.replace("bye") {
            store.apply(&document, &text, &op).expect("merged");
        }
        assert_eq!(store.text(&document, &text).expect("the text reads"), "bye");
        // An unrelated insert by another replica is not named by this draft's clear.
        let other = TextOp::Insert { id: craft_live::ElementId { replica: ReplicaId(9), counter: 0 }, after: None, text: '!' };
        store.apply(&document, &text, &other).expect("the other replica inserts");
        let cleared = draft.clear();
        assert_eq!(cleared.len(), 3, "only the three characters `bye` are named");
        for op in cleared {
            store.apply(&document, &text, &op).expect("merged");
        }
        assert_eq!(store.text(&document, &text).expect("the text reads"), "!");
    }
}
