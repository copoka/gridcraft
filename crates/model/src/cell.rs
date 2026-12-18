//! Cells.

use std::sync::{Arc, OnceLock};

use gridcraft_core::{RangeRef, Value};
use gridcraft_formula::Expr;
use serde::{Deserialize, Serialize};

use crate::python::PyCode;
use crate::style::StyleId;

/// A formula's canonical text, without the leading `=`, and the one owner of its parsed tree.
///
/// The text is a pure function of the tree, and printing it is the expensive half of a reference
/// rewrite (about 0.85 µs a formula on the §96 measurement). A formula built from a tree therefore
/// keeps the tree and prints the text when something first asks for it; a reader (a file write, a
/// JSON image, the formula bar) still sees exactly what the tree prints, because [`Deref`] renders
/// and caches it. A formula read from a file or typed by a user carries its text already.
///
/// The tree is stored once here and never duplicated beside it (nor behind an `Arc` of its own),
/// so a first read borrows the tree ([`Formula::with_expr`], [`Formula::expr_ref`]) without a
/// reference count or a pointer chase, and a structural rewrite stores an adjusted formula with
/// one allocation instead of two. Only a caller that needs an owned shared tree allocates one
/// ([`Formula::expr_arc`]).
///
/// A structural rewrite adjusts the tree once, in the command that moves the cells
/// (`adjust_clone_many`), and hands the adjusted tree here with its text still to print: the
/// adjustment is never deferred to a later read, so nothing has to resolve a tree twice.
///
/// [`Deref`]: std::ops::Deref
#[derive(Debug)]
pub struct FormulaText {
    text: OnceLock<String>,
    /// The parsed tree: the source of the text while it is pending, or the parse kept beside
    /// text read from a file or a saved image; `None` when the text doesn't parse or has no tree.
    tree: Option<Expr>,
}

impl FormulaText {
    /// Text that is already written (a file, a user's entry, a saved image).
    pub fn from_text(text: impl Into<String>) -> FormulaText {
        FormulaText { text: OnceLock::from(text.into()), tree: None }
    }

    /// Text that is already written beside the tree it parses to (a file or a saved image).
    pub fn settled(text: impl Into<String>, tree: Expr) -> FormulaText {
        FormulaText { text: OnceLock::from(text.into()), tree: Some(tree) }
    }

    /// A formula whose tree is the source of truth: the text is printed on first read.
    pub fn pending(tree: Expr) -> FormulaText {
        FormulaText { text: OnceLock::new(), tree: Some(tree) }
    }

    /// The canonical text, printing it from the tree the first time it is asked for.
    pub fn as_str(&self) -> &str {
        self.text.get_or_init(|| match &self.tree {
            Some(e) => gridcraft_formula::print(e),
            None => String::new(),
        })
    }

    /// Whether the text is still to be printed from the tree. A rewrite leaves a moved formula's
    /// text pending (the tree is what changed); a file or a user's entry carries the text.
    pub fn is_pending(&self) -> bool {
        self.text.get().is_none() && self.tree.is_some()
    }
}

impl Clone for FormulaText {
    fn clone(&self) -> FormulaText {
        FormulaText { text: self.text.clone(), tree: self.tree.clone() }
    }
}

impl std::ops::Deref for FormulaText {
    type Target = str;
    fn deref(&self) -> &str {
        self.as_str()
    }
}

impl AsRef<str> for FormulaText {
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

impl std::fmt::Display for FormulaText {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl PartialEq for FormulaText {
    fn eq(&self, other: &FormulaText) -> bool {
        self.as_str() == other.as_str()
    }
}

impl Eq for FormulaText {}

impl PartialEq<str> for FormulaText {
    fn eq(&self, other: &str) -> bool {
        self.as_str() == other
    }
}

impl PartialEq<&str> for FormulaText {
    fn eq(&self, other: &&str) -> bool {
        self.as_str() == *other
    }
}

impl PartialEq<String> for FormulaText {
    fn eq(&self, other: &String) -> bool {
        self.as_str() == other
    }
}

impl From<String> for FormulaText {
    fn from(text: String) -> FormulaText {
        FormulaText { text: OnceLock::from(text), tree: None }
    }
}

impl From<&str> for FormulaText {
    fn from(text: &str) -> FormulaText {
        FormulaText::from(text.to_string())
    }
}

impl Serialize for FormulaText {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

/// A parsed formula. `text` is the canonical formula text without the leading `=`.
///
/// Two formulas are equal when they say the same thing — the same text, array range and dynamic
/// mark; the cached tree is derived state and is not compared.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(from = "SavedFormula")]
pub struct Formula {
    pub text: FormulaText,
    /// Legacy array formula (Ctrl+Shift+Enter) covering this range; the formula lives in the
    /// top-left cell.
    pub array: Option<RangeRef>,
    /// Read from a file that marks this formula as a dynamic-array formula (cell metadata `cm`).
    /// The writer keeps the mark, so a formula Excel evaluates as an array is never saved as a
    /// legacy formula (which Excel evaluates with implicit intersection). Formulas entered or
    /// rewritten in GridCraft start without it, and the writer decides from their shape.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub dynamic: bool,
}

impl Formula {
    /// Parses `text` (with or without `=`). Unparseable formulas keep their text and evaluate to
    /// `#NAME?`.
    pub fn new(text: &str) -> Formula {
        let body = text.strip_prefix('=').unwrap_or(text);
        match gridcraft_formula::parse(body) {
            Ok(e) => Formula { text: FormulaText::settled(gridcraft_formula::print(&e), e), array: None, dynamic: false },
            Err(_) => Formula { text: FormulaText::from_text(body), array: None, dynamic: false },
        }
    }
    /// A formula from its tree: the text is printed when it is first read, not now.
    pub fn from_expr(e: Expr) -> Formula {
        Formula { text: FormulaText::pending(e), array: None, dynamic: false }
    }
    /// The parsed expression, re-parsing when no tree is cached.
    pub fn expr(&self) -> Option<Expr> {
        self.text.tree.clone().or_else(|| gridcraft_formula::parse(&self.text).ok())
    }
    /// The stored parsed tree, borrowed (`None` when the text has not been parsed and no tree
    /// is cached).
    pub fn expr_ref(&self) -> Option<&Expr> {
        self.text.tree.as_ref()
    }
    /// The parsed expression in a shared `Arc` (re-parses when no tree is cached). A caller that
    /// only reads the tree borrows it through [`with_expr`](Self::with_expr) or
    /// [`expr_ref`](Self::expr_ref) instead, with no allocation.
    pub fn expr_arc(&self) -> Option<Arc<Expr>> {
        self.text.tree.clone().map(Arc::new).or_else(|| gridcraft_formula::parse(&self.text).ok().map(Arc::new))
    }
    /// Whether a parsed tree is stored with the formula (read from a file, entered or rewritten).
    pub fn has_expr(&self) -> bool {
        self.text.tree.is_some()
    }
    /// Drops a tree kept beside settled text (its text stays the definition); a tree whose text
    /// is still pending is the definition and stays. Used where two states are compared by text,
    /// not by their cached trees.
    pub fn without_cached_tree(mut self) -> Formula {
        if self.text.text.get().is_some() {
            self.text.tree = None;
        }
        self
    }
    /// Runs `f` on the parsed expression, borrowing the stored tree or, when none is stored,
    /// a freshly parsed one that is dropped afterwards. Unlike [`expr`](Self::expr) it never copies
    /// the tree, and unlike [`expr_arc`](Self::expr_arc) it needs no reference count or `Arc`
    /// allocation. `None` when the text does not parse.
    pub fn with_expr<R>(&self, f: impl FnOnce(&Expr) -> R) -> Option<R> {
        match &self.text.tree {
            Some(e) => Some(f(e)),
            None => gridcraft_formula::parse(&self.text).ok().map(|e| f(&e)),
        }
    }
}

impl PartialEq for Formula {
    fn eq(&self, other: &Self) -> bool {
        self.text == other.text && self.array == other.array && self.dynamic == other.dynamic
    }
}

/// A formula as a saved workbook holds it: the tree is not saved. Reading one parses its text
/// once and caches the tree, so a workbook opened from JSON does not parse every formula again on
/// each recalculation. The text is kept as saved, and text that doesn't parse caches nothing, as
/// [`Formula::new`] does.
#[derive(Deserialize)]
struct SavedFormula {
    text: String,
    array: Option<RangeRef>,
    #[serde(default)]
    dynamic: bool,
}

impl From<SavedFormula> for Formula {
    fn from(f: SavedFormula) -> Formula {
        let text = match gridcraft_formula::parse(&f.text) {
            Ok(e) => FormulaText::settled(f.text, e),
            Err(_) => FormulaText::from_text(f.text),
        };
        Formula { text, array: f.array, dynamic: f.dynamic }
    }
}

/// A static picture stored as cell content, independent of floating drawing anchors.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CellPicture {
    /// Encoded PNG/JPEG bytes, base64 in JSON. Sheet entries share the payload through Arc.
    #[serde(with = "crate::b64")]
    pub data: Vec<u8>,
    pub mime: String,
    pub alt: String,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Cell {
    /// Constant value, or the cached result of the formula or Python code.
    pub value: Value,
    pub formula: Option<Arc<Formula>>,
    pub style: StyleId,
    /// Python code, for a Python cell (which has no formula).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub py: Option<Arc<PyCode>>,
}

impl Cell {
    pub fn value(v: Value) -> Cell {
        Cell { value: v, formula: None, style: StyleId::DEFAULT, py: None }
    }
    pub fn formula(f: Formula) -> Cell {
        Cell { value: Value::Empty, formula: Some(Arc::new(f)), style: StyleId::DEFAULT, py: None }
    }
    /// A value cell with this style.
    pub fn styled(v: Value, style: StyleId) -> Cell {
        Cell { value: v, formula: None, style, py: None }
    }
    /// No value, no formula, no Python code and the default style: storing it is pointless.
    pub fn is_blank(&self) -> bool {
        self.value.is_empty() && self.formula.is_none() && self.style == StyleId::DEFAULT && self.py.is_none()
    }
    /// Whether the cell holds content (a value, a formula or Python code), formats aside.
    pub fn has_content(&self) -> bool {
        !self.value.is_empty() || self.formula.is_some() || self.py.is_some()
    }
    /// Removes the content (value, formula and Python code), keeping the style.
    pub fn clear_content(&mut self) {
        self.value = Value::Empty;
        self.formula = None;
        self.py = None;
    }
    /// What the formula bar shows: a formula, a Python cell's code, or the value.
    pub fn input_text(&self) -> String {
        if let Some(py) = &self.py {
            return py.code.clone();
        }
        if let Some(f) = &self.formula {
            return format!("={}", f.text);
        }
        match &self.value {
            Value::Text(t) => {
                // Text that would parse as something else is shown with its apostrophe by Excel
                // only when entered that way; we show it plainly.
                t.to_string()
            }
            v => v.display(),
        }
    }
    /// What the formula bar shows when not editing: [`input_text`](Self::input_text), with a
    /// legacy array formula in braces (`{=A1:A2*2}`).
    pub fn bar_text(&self) -> String {
        match &self.formula {
            Some(f) if f.array.is_some() => format!("{{={}}}", f.text),
            _ => self.input_text(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gridcraft_core::CellRef;

    #[test]
    fn formulas_read_from_json_keep_their_text_and_cache_the_tree() -> Result<(), serde_json::Error> {
        let mut array = Formula::new("=A1:B2*2");
        array.array = Some(RangeRef::new(CellRef::new(0, 2), CellRef::new(1, 3)));
        array.dynamic = true;
        for f in [Formula::new("=SUM(A1:A3)+'My Sheet'!B2"), Formula::new("=LET(x,A1*2,x+1)"), array] {
            let back: Formula = serde_json::from_str(&serde_json::to_string(&f)?)?;
            assert!(back.has_expr(), "{}: the tree is cached after reading", f.text);
            assert_eq!(back, f);
        }
        // Saved text is kept as written, even when the canonical print differs, and its tree is
        // the one the text parses to.
        let back: Formula = serde_json::from_str(r#"{"text": "sum( a1 , 2 )", "array": null}"#)?;
        assert_eq!(back.text, "sum( a1 , 2 )");
        assert!(!back.dynamic);
        assert_eq!(back.expr(), gridcraft_formula::parse("sum( a1 , 2 )").ok());
        assert!(back.has_expr());
        // Text that doesn't parse caches nothing, as `Formula::new` does.
        let bad = Formula::new("=SUM(");
        let back: Formula = serde_json::from_str(&serde_json::to_string(&bad)?)?;
        assert_eq!(back, bad);
        assert!(!back.has_expr());
        Ok(())
    }

    /// A formula built from its tree prints the text on first read, so a rewrite that adjusts a
    /// tree does not print it, and a reader (a JSON image here) still gets the canonical text.
    #[test]
    fn a_formula_from_a_tree_prints_its_text_on_first_read() -> Result<(), serde_json::Error> {
        let f = Formula::from_expr(gridcraft_formula::parse("A1+ 1").expect("a formula"));
        assert!(f.has_expr(), "the tree is stored with the formula");
        assert!(f.text.is_pending(), "the text is the tree's to print");
        // A read borrows the stored tree: every reader gets the same tree, no copy made.
        let tree = f.expr_ref().expect("tree") as *const Expr;
        assert_eq!(f.expr_ref().expect("tree") as *const Expr, tree, "reading borrows the one stored tree");
        assert_eq!(f.with_expr(gridcraft_formula::print).as_deref(), Some("A1+1"), "reading borrows the stored tree");
        assert_eq!(f.text.as_str(), "A1+1", "reading it prints the canonical text");
        assert!(!f.text.is_pending(), "and the print is kept");
        let json = serde_json::to_string(&Formula::from_expr(gridcraft_formula::parse("SUM(A1:A2)").expect("a formula")))?;
        assert!(json.contains("\"text\":\"SUM(A1:A2)\""), "an image carries the printed text: {json}");
        // Text a file saved is kept as written, whether or not it parses.
        let read: Formula = serde_json::from_str(r#"{"text": "sum( a1 , 2 )", "array": null}"#)?;
        assert_eq!(read.text.as_str(), "sum( a1 , 2 )");
        assert!(read.has_expr(), "text that parses keeps its tree");
        Ok(())
    }

    #[test]
    fn dropping_a_cached_tree_keeps_a_pending_definition_and_lets_text_parse_again() {
        // A tree whose text is still pending is the definition: dropping cached trees must keep it.
        let pending = Formula::from_expr(gridcraft_formula::parse("A1+ 1").expect("a formula"));
        let kept = pending.clone().without_cached_tree();
        assert!(kept.has_expr(), "the pending tree stays");
        assert_eq!(kept.text.as_str(), "A1+1", "and still prints its text");
        // A settled text's tree is only a cache: dropping it leaves the text, which parses again.
        let settled = Formula::new("=SUM( A1:A3 )");
        assert!(settled.has_expr());
        let raw = settled.without_cached_tree();
        assert!(!raw.has_expr(), "the cached tree is gone");
        assert_eq!(raw.text.as_str(), "SUM(A1:A3)", "the text stays the definition");
        assert_eq!(raw.with_expr(gridcraft_formula::print).as_deref(), Some("SUM(A1:A3)"), "a read parses the text again");
    }

    #[test]
    fn a_workbook_read_from_json_has_every_formula_tree() -> Result<(), Box<dyn std::error::Error>> {
        let mut wb = crate::Workbook::new();
        let mut array = Formula::new("=A1:A3*2");
        array.array = Some(RangeRef::new(CellRef::new(0, 3), CellRef::new(2, 3)));
        let sheet = wb.sheet_mut(0).ok_or("no sheet")?;
        sheet.cells.set(CellRef::new(0, 0), Cell::value(Value::Number(1.0)));
        sheet.cells.set(CellRef::new(0, 1), Cell::formula(Formula::new("=SUM(A1:A3)")));
        sheet.cells.set(CellRef::new(1, 1), Cell::formula(Formula::new("=IF(A1>0,\"yes\",\"no\")")));
        sheet.cells.set(CellRef::new(2, 1), Cell::formula(Formula::new("=SUM(")));
        sheet.cells.set(CellRef::new(0, 3), Cell::formula(array));
        let json = serde_json::to_string(&wb)?;
        let back: crate::Workbook = serde_json::from_str(&json)?;
        let (before, after) = (wb.sheet(0).ok_or("no sheet")?, back.sheet(0).ok_or("no sheet")?);
        let mut formulas = 0;
        for (c, cell) in before.cells.iter() {
            let (Some(f), Some(read)) = (&cell.formula, after.cell(c).and_then(|cell| cell.formula.as_ref())) else { continue };
            assert_eq!(read, f, "{c:?}: text, tree and flags as saved");
            assert_eq!(read.has_expr(), gridcraft_formula::parse(&f.text).is_ok(), "{c:?}: every formula that parses has its tree");
            formulas += 1;
        }
        assert_eq!(formulas, 4);
        Ok(())
    }
}
