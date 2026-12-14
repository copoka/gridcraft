//! Cells.

use std::sync::{Arc, OnceLock};

use gridcraft_core::{RangeRef, Value};
use gridcraft_formula::Expr;
use serde::{Deserialize, Serialize};

use crate::python::PyCode;
use crate::style::StyleId;

/// A structural reference rewrite a formula defers until something reads its tree or text: the
/// host sheet (`host`) the formula lives on, the edited sheet (`target`) and the edits in the
/// order the command applied them. One value, behind an `Arc`, is shared by every formula a
/// reference rewrite moved on its sheet; the formula keeps its old tree and applies this the first
/// time its text or expression is read.
#[derive(Debug)]
pub(crate) struct PendingAdjust {
    host: String,
    target: String,
    edits: Vec<gridcraft_formula::adjust::Edit>,
}

impl PendingAdjust {
    pub(crate) fn new(host: &str, target: &str, edits: &[gridcraft_formula::adjust::Edit]) -> PendingAdjust {
        PendingAdjust { host: host.to_owned(), target: target.to_owned(), edits: edits.to_vec() }
    }
    fn apply(&self, tree: &Expr) -> Option<Expr> {
        gridcraft_formula::adjust::adjust_clone_many(tree, &self.host, &self.target, &self.edits)
    }
}

/// A formula's canonical text, without the leading `=`.
///
/// The text is a pure function of the tree, and printing it is the expensive half of a reference
/// rewrite (about 0.85 µs a formula on the §96 measurement). A formula built from a tree therefore
/// keeps the tree and prints the text when something first asks for it; a reader (a file write, a
/// JSON image, the formula bar) still sees exactly what the tree prints, because [`Deref`] renders
/// and caches it. A formula read from a file or typed by a user carries its text already.
///
/// A rewritten formula may also carry a [`PendingAdjust`]: it keeps the tree it had before the
/// structural edit and applies the edit's adjustment to a copy on the first read of its text or
/// tree, so a command that moves thousands of formulas does not rebuild every tree eagerly.
///
/// [`Deref`]: std::ops::Deref
#[derive(Debug)]
pub struct FormulaText {
    text: OnceLock<String>,
    /// The tree to print from while the text is pending; `None` when the text came from a file or
    /// a user and there is nothing to print. With a pending adjustment this is the tree before the
    /// edit.
    tree: Option<Arc<Expr>>,
    /// The reference adjustment this formula has not applied yet; `None` when its tree is current.
    pending: Option<Arc<PendingAdjust>>,
    /// The adjusted tree, built on the first read of a formula with a pending adjustment.
    resolved: OnceLock<Arc<Expr>>,
}

impl FormulaText {
    /// Text that is already written (a file, a user's entry, a saved image).
    pub fn from_text(text: impl Into<String>) -> FormulaText {
        FormulaText { text: OnceLock::from(text.into()), tree: None, pending: None, resolved: OnceLock::new() }
    }

    /// A formula whose tree is the source of truth: the text is printed on first read.
    pub fn pending(tree: Arc<Expr>) -> FormulaText {
        FormulaText { text: OnceLock::new(), tree: Some(tree), pending: None, resolved: OnceLock::new() }
    }

    /// A formula whose tree is the one before a structural edit: the adjustment is applied to a
    /// copy on the first read of the tree or text.
    pub(crate) fn pending_rewrite(tree: Arc<Expr>, adjust: Arc<PendingAdjust>) -> FormulaText {
        FormulaText { text: OnceLock::new(), tree: Some(tree), pending: Some(adjust), resolved: OnceLock::new() }
    }

    /// Whether the formula still carries an unapplied reference adjustment.
    pub(crate) fn has_pending_adjust(&self) -> bool {
        self.pending.is_some()
    }

    /// The adjusted tree of a formula with a pending adjustment, built once and kept; `None` for a
    /// formula whose tree is already current.
    pub(crate) fn adjusted_tree(&self) -> Option<Arc<Expr>> {
        let pending = self.pending.as_ref()?;
        let old = self.tree.as_ref()?;
        Some(Arc::clone(self.resolved.get_or_init(|| match pending.apply(old) {
            Some(adjusted) => Arc::new(adjusted),
            None => Arc::clone(old),
        })))
    }

    /// The canonical text, printing it from the tree the first time it is asked for.
    pub fn as_str(&self) -> &str {
        self.text.get_or_init(|| {
            if let Some(tree) = self.adjusted_tree() {
                return gridcraft_formula::print(&tree);
            }
            match &self.tree {
                Some(e) => gridcraft_formula::print(e),
                None => String::new(),
            }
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
        FormulaText { text: self.text.clone(), tree: self.tree.clone(), pending: self.pending.clone(), resolved: self.resolved.clone() }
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
        FormulaText { text: OnceLock::from(text), tree: None, pending: None, resolved: OnceLock::new() }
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
/// mark; the cached tree is derived state and is not compared (a formula whose tree still waits
/// for a pending adjustment equals the formula whose tree was built eagerly).
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(from = "SavedFormula")]
pub struct Formula {
    pub text: FormulaText,
    #[serde(skip)]
    pub expr: Option<Arc<Expr>>,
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
            Ok(e) => Formula { text: FormulaText::from_text(gridcraft_formula::print(&e)), expr: Some(Arc::new(e)), array: None, dynamic: false },
            Err(_) => Formula { text: FormulaText::from_text(body), expr: None, array: None, dynamic: false },
        }
    }
    /// A formula from its tree: the text is printed when it is first read, not now.
    pub fn from_expr(e: Expr) -> Formula {
        let e = Arc::new(e);
        Formula { text: FormulaText::pending(Arc::clone(&e)), expr: Some(e), array: None, dynamic: false }
    }
    /// A formula whose tree is `tree` (the one before a structural edit) and whose reference
    /// adjustment `adjust` is applied on the first read of its text or tree. The old tree stays
    /// shared with the snapshot the edit started from.
    pub(crate) fn with_pending_adjust(tree: Arc<Expr>, adjust: Arc<PendingAdjust>, array: Option<RangeRef>, dynamic: bool) -> Formula {
        Formula { text: FormulaText::pending_rewrite(Arc::clone(&tree), adjust), expr: Some(tree), array, dynamic }
    }
    /// The parsed expression, re-parsing when no tree is cached.
    pub fn expr(&self) -> Option<Expr> {
        if self.text.has_pending_adjust() {
            return self.text.adjusted_tree().map(|tree| (*tree).clone());
        }
        self.expr.as_deref().cloned().or_else(|| gridcraft_formula::parse(&self.text).ok())
    }
    /// The parsed expression without copying it (re-parses when no tree is cached).
    pub fn expr_arc(&self) -> Option<Arc<Expr>> {
        if self.text.has_pending_adjust() {
            return self.text.adjusted_tree();
        }
        self.expr.clone().or_else(|| gridcraft_formula::parse(&self.text).ok().map(Arc::new))
    }
    /// Runs `f` on the parsed expression, borrowing the cached tree or, when none is cached,
    /// a freshly parsed one that is dropped afterwards. Unlike [`expr`](Self::expr) it never copies
    /// the tree, and unlike [`expr_arc`](Self::expr_arc) it needs no reference count or `Arc`
    /// allocation. `None` when the text does not parse.
    pub fn with_expr<R>(&self, f: impl FnOnce(&Expr) -> R) -> Option<R> {
        if self.text.has_pending_adjust() {
            let tree = self.text.adjusted_tree()?;
            return Some(f(&tree));
        }
        match &self.expr {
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
        let expr = gridcraft_formula::parse(&f.text).ok().map(Arc::new);
        Formula { text: FormulaText::from(f.text), expr, array: f.array, dynamic: f.dynamic }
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
            assert!(back.expr.is_some(), "{}: the tree is cached after reading", f.text);
            assert_eq!(back, f);
        }
        // Saved text is kept as written, even when the canonical print differs, and its tree is
        // the one the text parses to.
        let back: Formula = serde_json::from_str(r#"{"text": "sum( a1 , 2 )", "array": null}"#)?;
        assert_eq!(back.text, "sum( a1 , 2 )");
        assert!(!back.dynamic);
        assert_eq!(back.expr.as_deref(), gridcraft_formula::parse("sum( a1 , 2 )").ok().as_ref());
        assert!(back.expr.is_some());
        // Text that doesn't parse caches nothing, as `Formula::new` does.
        let bad = Formula::new("=SUM(");
        let back: Formula = serde_json::from_str(&serde_json::to_string(&bad)?)?;
        assert_eq!(back, bad);
        assert!(back.expr.is_none());
        Ok(())
    }

    /// A formula built from its tree prints the text on first read, so a rewrite that adjusts a
    /// tree does not print it, and a reader (a JSON image here) still gets the canonical text.
    #[test]
    fn a_formula_from_a_tree_prints_its_text_on_first_read() -> Result<(), serde_json::Error> {
        let f = Formula::from_expr(gridcraft_formula::parse("A1+ 1").expect("a formula"));
        assert!(f.text.is_pending(), "the text is the tree's to print");
        assert_eq!(f.text.as_str(), "A1+1", "reading it prints the canonical text");
        assert!(!f.text.is_pending(), "and the print is kept");
        let json = serde_json::to_string(&Formula::from_expr(gridcraft_formula::parse("SUM(A1:A2)").expect("a formula")))?;
        assert!(json.contains("\"text\":\"SUM(A1:A2)\""), "an image carries the printed text: {json}");
        // Text a file saved is kept as written, whether or not it parses.
        let read: Formula = serde_json::from_str(r#"{"text": "sum( a1 , 2 )", "array": null}"#)?;
        assert_eq!(read.text.as_str(), "sum( a1 , 2 )");
        Ok(())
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
            assert_eq!(read.expr.is_some(), gridcraft_formula::parse(&f.text).is_ok(), "{c:?}: every formula that parses has its tree");
            formulas += 1;
        }
        assert_eq!(formulas, 4);
        Ok(())
    }
}
