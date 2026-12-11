//! Moving the anchors of kept drawing content for a structural line edit.
//!
//! A sheet can keep form controls and embedded objects that the model does not read: their
//! position lives in the sheet's legacy VML drawing (an `<x:Anchor>` in the shape's
//! `x:ClientData`) and in the DrawingML `<anchor>` markers of the kept `<controls>`/`<oleObjects>`
//! elements. The model holds those parts opaquely, so [`gridcraft_model::Sheet::shift_features`]
//! cannot move them. This module reads their anchors before an edit and, after the lines moved,
//! writes the shifted anchors back with the rule modelled objects follow
//! ([`gridcraft_model::shift::shift_object_anchor`]): an absolute anchor stays, a move-only one
//! keeps its size, a move-and-size one is re-fitted, and a line deleted out from under an edge
//! collapses that edge onto the nearest surviving line.
//!
//! [`snapshot_kept_parts`] reads the kept drawing parts themselves as plain data so a document
//! image can carry them: a structural undo then recreates the drawing on a replica that held no
//! copy of it, rather than leaving it at stale coordinates (see [`restore_kept_parts`] and
//! `docs/collab/adapters.md`).

use std::collections::BTreeMap;
use std::sync::Arc;

use gridcraft_core::{CellRef, MAX_COLS, MAX_ROWS};
use gridcraft_formula::adjust::Axis;
use gridcraft_model::shift::{object_anchor_corner, shift_object_anchor};
use gridcraft_model::{Anchor, AnchorMode, PreservedPart, PreservedRel, PreservedXml, Sheet, Style};
use serde::{Deserialize, Serialize};

use crate::passthrough::shape_spans;
use crate::tables::EMU_PER_PX;

type Corner = (u32, u32, f32, f32);
/// A `from`/`to` marker: column, offset in EMU, row, offset in EMU.
type Marker = (u32, i64, u32, i64);

/// The kept drawing anchors of one sheet as they stood before a line edit.
///
/// The value is plain data (indices plus [`Anchor`]s), so a document image can carry it across
/// the wire and a receiver can move its own kept parts to the recorded positions.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct KeptDrawings {
    shapes: Vec<KeptShape>,
    elements: Vec<KeptElement>,
}

impl KeptDrawings {
    /// Whether the sheet keeps no anchored drawing at all.
    pub fn is_empty(&self) -> bool {
        self.shapes.is_empty() && self.elements.is_empty()
    }
}

/// The kept drawing *parts* of one sheet as raw data: the VML drawing and the kept
/// `<controls>`/`<oleObjects>` elements, together with the parts and relationships their bytes
/// name. Plain data, so a document image carries the drawing itself and a replica that held no
/// copy of it can recreate one on a structural undo.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct KeptDrawingParts {
    /// The sheet's legacy VML drawing (its bytes plus its own relationships), if it keeps one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vml: Option<KeptDrawingPart>,
    /// The kept `<controls>`/`<oleObjects>` elements, in file order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub elements: Vec<KeptDrawingElement>,
    /// Parts the VML drawing and the kept elements reach (preview images, OLE binaries).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub parts: Vec<KeptDrawingPart>,
    /// The sheet relationships the kept elements name.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rels: Vec<KeptDrawingRel>,
}

impl KeptDrawingParts {
    /// Whether the sheet keeps no drawing part to carry.
    pub fn is_empty(&self) -> bool {
        self.vml.is_none() && self.elements.is_empty() && self.parts.is_empty() && self.rels.is_empty()
    }
}

/// One kept part's bytes and relationships, plain data.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct KeptDrawingPart {
    pub name: String,
    pub content_type: String,
    pub data: Vec<u8>,
    pub rels: Vec<KeptDrawingRel>,
    /// Differential formats its XML refers to by `dxfId` (kept PivotTables on a drawing sheet).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dxfs: Vec<(u32, Style)>,
    /// Custom number formats its XML refers to by `numFmtId`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub num_fmts: Vec<(u32, String)>,
}

/// A relationship of a kept part or sheet, plain data.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct KeptDrawingRel {
    pub id: String,
    pub rel_type: String,
    pub target: String,
    pub external: bool,
}

/// A kept owner XML element (`<controls>`/`<oleObjects>`), plain data.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct KeptDrawingElement {
    pub slot: String,
    pub xml: String,
}

impl KeptDrawingPart {
    fn from_preserved(part: &PreservedPart) -> KeptDrawingPart {
        KeptDrawingPart {
            name: part.name.clone(),
            content_type: part.content_type.clone(),
            data: part.data.to_vec(),
            rels: part.rels.iter().map(KeptDrawingRel::from_preserved).collect(),
            dxfs: part.dxfs.clone(),
            num_fmts: part.num_fmts.clone(),
        }
    }

    fn to_preserved(&self) -> PreservedPart {
        PreservedPart {
            name: self.name.clone(),
            content_type: self.content_type.clone(),
            data: Arc::from(self.data.as_slice()),
            rels: self.rels.iter().map(KeptDrawingRel::to_preserved).collect(),
            dxfs: self.dxfs.clone(),
            num_fmts: self.num_fmts.clone(),
        }
    }
}

impl KeptDrawingRel {
    fn from_preserved(rel: &PreservedRel) -> KeptDrawingRel {
        KeptDrawingRel { id: rel.id.clone(), rel_type: rel.rel_type.clone(), target: rel.target.clone(), external: rel.external }
    }

    fn to_preserved(&self) -> PreservedRel {
        PreservedRel { id: self.id.clone(), rel_type: self.rel_type.clone(), target: self.target.clone(), external: self.external }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct KeptShape {
    /// Index among the `<v:shape>` elements of the kept VML drawing.
    index: usize,
    anchor: Anchor,
    corner: Corner,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct KeptElement {
    /// Index into [`gridcraft_model::Preserved::elements`].
    element: usize,
    /// Index among the `<anchor>` elements of that kept XML.
    anchor: usize,
    value: Anchor,
    corner: Corner,
}

/// Why a kept drawing's anchors could not be read or moved.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum KeptAnchorError {
    /// The kept VML drawing is not UTF-8 text.
    NotUtf8,
    /// An anchor is not the eight comma-separated numbers the VML format uses.
    MalformedAnchor,
}

impl std::fmt::Display for KeptAnchorError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            KeptAnchorError::NotUtf8 => f.write_str("the kept VML drawing is not UTF-8 text"),
            KeptAnchorError::MalformedAnchor => f.write_str("a kept drawing has an anchor that is not eight comma-separated numbers"),
        }
    }
}

impl std::error::Error for KeptAnchorError {}

/// Reads the anchors of the sheet's kept drawing content before an edit. An empty result means
/// there is nothing to move: no kept VML drawing and no kept `<controls>`/`<oleObjects>` anchor.
pub fn snapshot_kept_drawings(sheet: &Sheet) -> Result<KeptDrawings, KeptAnchorError> {
    let Some(preserved) = sheet.preserved.as_deref() else { return Ok(KeptDrawings::default()) };
    let mut drawings = KeptDrawings::default();
    if let Some(vml) = &preserved.vml {
        let text = std::str::from_utf8(&vml.data).map_err(|_| KeptAnchorError::NotUtf8)?;
        for (index, (from, to)) in shape_spans(text).into_iter().enumerate() {
            let shape = text.get(from..to).ok_or(KeptAnchorError::MalformedAnchor)?;
            let Some(anchor) = vml_anchor(shape, sheet)? else { continue };
            if anchor.mode == AnchorMode::Absolute {
                continue;
            }
            drawings.shapes.push(KeptShape { index, anchor, corner: object_anchor_corner(sheet, &anchor) });
        }
    }
    for (element, kept) in preserved.elements.iter().enumerate() {
        if !matches!(kept.slot.as_str(), "controls" | "oleObjects") {
            continue;
        }
        for (anchor, value) in element_anchors(&kept.xml, sheet)? {
            if value.mode == AnchorMode::Absolute {
                continue;
            }
            drawings.elements.push(KeptElement { element, anchor, value, corner: object_anchor_corner(sheet, &value) });
        }
    }
    Ok(drawings)
}

/// Moves the anchors [`snapshot_kept_drawings`] read for `count` rows/columns inserted (`insert`)
/// or deleted at `at`. `sheet` is the document after the lines moved; the kept parts are left as
/// they were if there is nothing to move.
pub fn shift_kept_drawings(sheet: &mut Sheet, drawings: KeptDrawings, axis: Axis, at: u32, count: u32, insert: bool) -> Result<(), KeptAnchorError> {
    if drawings.is_empty() {
        return Ok(());
    }
    let moved_shapes: Vec<(usize, Anchor)> =
        drawings.shapes.iter().map(|shape| (shape.index, shift_object_anchor(sheet, shape.anchor, shape.corner, axis, at, count, insert))).collect();
    let mut moved_elements: BTreeMap<usize, Vec<(usize, Anchor)>> = BTreeMap::new();
    for element in &drawings.elements {
        let moved = shift_object_anchor(sheet, element.value, element.corner, axis, at, count, insert);
        moved_elements.entry(element.element).or_default().push((element.anchor, moved));
    }
    apply_kept_anchors(sheet, &moved_shapes, &moved_elements)
}

/// Rewrites the kept drawing anchors to positions a [`KeptDrawings`] value recorded elsewhere (a
/// document image carried across the wire). The receiver keeps its own kept parts; a shape or
/// element it does not hold is skipped, so an image never creates drawing content, only moves it.
pub fn restore_kept_drawings(sheet: &mut Sheet, drawings: &KeptDrawings) -> Result<(), KeptAnchorError> {
    if drawings.is_empty() {
        return Ok(());
    }
    let moved_shapes: Vec<(usize, Anchor)> = drawings.shapes.iter().map(|shape| (shape.index, shape.anchor)).collect();
    let mut moved_elements: BTreeMap<usize, Vec<(usize, Anchor)>> = BTreeMap::new();
    for element in &drawings.elements {
        moved_elements.entry(element.element).or_default().push((element.anchor, element.value));
    }
    apply_kept_anchors(sheet, &moved_shapes, &moved_elements)
}

/// Reads the sheet's kept drawing parts — the VML drawing, the kept `<controls>`/`<oleObjects>`
/// elements, and the parts and relationships they reach — as plain data a document image can carry.
/// Empty when the sheet keeps no anchored drawing.
pub fn snapshot_kept_parts(sheet: &Sheet) -> KeptDrawingParts {
    let Some(preserved) = sheet.preserved.as_deref() else { return KeptDrawingParts::default() };
    if !preserved.has_anchored_drawings() {
        return KeptDrawingParts::default();
    }
    KeptDrawingParts {
        vml: preserved.vml.as_ref().map(KeptDrawingPart::from_preserved),
        elements: preserved
            .elements
            .iter()
            .filter(|element| matches!(element.slot.as_str(), "controls" | "oleObjects"))
            .map(|element| KeptDrawingElement { slot: element.slot.clone(), xml: element.xml.clone() })
            .collect(),
        parts: preserved.parts.iter().map(KeptDrawingPart::from_preserved).collect(),
        rels: preserved.rels.iter().map(KeptDrawingRel::from_preserved).collect(),
    }
}

/// Installs a document image's kept drawing parts into the sheet's preserved content. The drawing
/// parts it carries replace the sheet's own (the image recorded them at the image's line sizes), so
/// a structural undo recreates the drawing on a replica that held no copy of it; the sheet's other
/// unmodelled parts (pivots, printer settings, chart sheets) are untouched.
pub fn restore_kept_parts(sheet: &mut Sheet, drawings: &KeptDrawingParts) {
    if drawings.is_empty() {
        return;
    }
    let preserved = sheet.preserved.get_or_insert_with(|| Arc::new(gridcraft_model::Preserved::default()));
    let preserved = Arc::make_mut(preserved);
    preserved.vml = drawings.vml.as_ref().map(KeptDrawingPart::to_preserved);
    preserved.elements.retain(|element| !matches!(element.slot.as_str(), "controls" | "oleObjects"));
    preserved.elements.extend(drawings.elements.iter().map(|element| PreservedXml { slot: element.slot.clone(), xml: element.xml.clone() }));
    for part in &drawings.parts {
        let kept = part.to_preserved();
        match preserved.parts.iter_mut().find(|known| known.name == kept.name) {
            Some(slot) => *slot = kept,
            None => preserved.parts.push(kept),
        }
    }
    for rel in &drawings.rels {
        let kept = rel.to_preserved();
        match preserved.rels.iter_mut().find(|known| known.id == kept.id) {
            Some(slot) => *slot = kept,
            None => preserved.rels.push(kept),
        }
    }
}

/// Writes the given anchors into the sheet's kept VML and element XML. Read and rewrite against
/// the sheet before taking the kept parts mutably: the rewriters need the sheet's current
/// geometry.
fn apply_kept_anchors(
    sheet: &mut Sheet,
    moved_shapes: &[(usize, Anchor)],
    moved_elements: &BTreeMap<usize, Vec<(usize, Anchor)>>,
) -> Result<(), KeptAnchorError> {
    let rewritten_vml = match sheet.preserved.as_deref().and_then(|preserved| preserved.vml.as_ref()) {
        Some(vml) => {
            let text = std::str::from_utf8(&vml.data).map_err(|_| KeptAnchorError::NotUtf8)?;
            Some(rewrite_vml(text, moved_shapes, sheet)?)
        }
        None => None,
    };
    let mut rewritten_elements = Vec::with_capacity(moved_elements.len());
    for (&element, anchors) in moved_elements {
        let Some(kept) = sheet.preserved.as_deref().and_then(|preserved| preserved.elements.get(element)) else { continue };
        rewritten_elements.push((element, rewrite_element_anchors(&kept.xml, anchors, sheet)?));
    }
    let Some(preserved) = sheet.preserved.as_mut() else { return Ok(()) };
    let preserved = Arc::make_mut(preserved);
    if let (Some(rewritten), Some(vml)) = (rewritten_vml, preserved.vml.as_mut()) {
        vml.data = Arc::from(rewritten.into_bytes());
    }
    for (element, xml) in rewritten_elements {
        if let Some(kept) = preserved.elements.get_mut(element) {
            kept.xml = xml;
        }
    }
    Ok(())
}

/// The VML text with the given shapes' anchors and style positions rewritten.
fn rewrite_vml(text: &str, moved: &[(usize, Anchor)], sheet: &Sheet) -> Result<String, KeptAnchorError> {
    let spans = shape_spans(text);
    let mut out = String::with_capacity(text.len());
    let mut last = 0;
    for (index, (from, to)) in spans.into_iter().enumerate() {
        let Some((_, anchor)) = moved.iter().find(|(moved, _)| *moved == index) else { continue };
        let shape = text.get(from..to).ok_or(KeptAnchorError::MalformedAnchor)?;
        let shape = rewrite_vml_shape(shape, anchor, sheet)?;
        out.push_str(text.get(last..from).ok_or(KeptAnchorError::MalformedAnchor)?);
        out.push_str(&shape);
        last = to;
    }
    out.push_str(text.get(last..).ok_or(KeptAnchorError::MalformedAnchor)?);
    Ok(out)
}

fn rewrite_vml_shape(shape: &str, anchor: &Anchor, sheet: &Sheet) -> Result<String, KeptAnchorError> {
    let Some((from, to)) = element_range(shape, "Anchor") else { return Ok(shape.to_string()) };
    let numbers = vml_values(sheet, anchor);
    let anchor_text = numbers.iter().map(i64::to_string).collect::<Vec<_>>().join(", ");
    let mut out = String::with_capacity(shape.len());
    out.push_str(&shape[..from]);
    out.push_str(&anchor_text);
    out.push_str(&shape[to..]);
    let positioned = style_position(sheet, anchor);
    Ok(rewrite_style(&out, &positioned))
}

fn rewrite_element_anchors(xml: &str, moved: &[(usize, Anchor)], sheet: &Sheet) -> Result<String, KeptAnchorError> {
    let mut out = String::with_capacity(xml.len());
    let mut last = 0;
    let mut from = 0;
    let mut index = 0;
    while let Some(element) = find_element(xml, "anchor", &mut from) {
        let Some((_, anchor)) = moved.iter().find(|(moved, _)| *moved == index) else {
            index += 1;
            continue;
        };
        index += 1;
        out.push_str(xml.get(last..element.start).ok_or(KeptAnchorError::MalformedAnchor)?);
        let block = xml.get(element.start..element.end).ok_or(KeptAnchorError::MalformedAnchor)?;
        out.push_str(&rewrite_element_anchor(block, anchor, sheet)?);
        last = element.end;
    }
    out.push_str(xml.get(last..).ok_or(KeptAnchorError::MalformedAnchor)?);
    Ok(out)
}

/// Rewrites the `from`/`to` markers inside one kept `<anchor>` element.
fn rewrite_element_anchor(block: &str, anchor: &Anchor, sheet: &Sheet) -> Result<String, KeptAnchorError> {
    let ((col1, off1, row1, off2), (col2, off3, row2, off4)) = marker_values(sheet, anchor);
    let mut out = block.to_string();
    out = rewrite_marker(&out, "from", col1, off1, row1, off2)?;
    out = rewrite_marker(&out, "to", col2, off3, row2, off4)?;
    Ok(out)
}

fn rewrite_marker(text: &str, local: &str, col: u32, col_off: i64, row: u32, row_off: i64) -> Result<String, KeptAnchorError> {
    let Some((from, to)) = element_range(text, local) else { return Ok(text.to_string()) };
    let mut inner = text.get(from..to).ok_or(KeptAnchorError::MalformedAnchor)?.to_string();
    inner = replace_child(&inner, "col", &col.to_string())?;
    inner = replace_child(&inner, "colOff", &col_off.to_string())?;
    inner = replace_child(&inner, "row", &row.to_string())?;
    inner = replace_child(&inner, "rowOff", &row_off.to_string())?;
    let mut out = String::with_capacity(text.len());
    out.push_str(&text[..from]);
    out.push_str(&inner);
    out.push_str(&text[to..]);
    Ok(out)
}

fn replace_child(text: &str, local: &str, value: &str) -> Result<String, KeptAnchorError> {
    let Some((from, to)) = element_range(text, local) else { return Ok(text.to_string()) };
    let mut out = String::with_capacity(text.len());
    out.push_str(&text[..from]);
    out.push_str(value);
    out.push_str(&text[to..]);
    Ok(out)
}

/// A VML `x:Anchor` (`left column, left offset, top row, top offset, right column, right offset,
/// bottom row, bottom offset`; offsets in pixels).
fn vml_anchor(shape: &str, sheet: &Sheet) -> Result<Option<Anchor>, KeptAnchorError> {
    let Some((from, to)) = element_range(shape, "Anchor") else { return Ok(None) };
    let numbers = anchor_numbers(shape.get(from..to).ok_or(KeptAnchorError::MalformedAnchor)?)?;
    let [c1, dx1, r1, dy1, c2, dx2, r2, dy2] = numbers;
    let col = |c: i64| c.clamp(0, MAX_COLS as i64 - 1) as u32;
    let row = |r: i64| r.clamp(0, MAX_ROWS as i64 - 1) as u32;
    let off = |v: i64| v.clamp(0, 10_000) as f32;
    let cell = CellRef::new(row(r1), col(c1));
    let x1 = sheet.col_left(cell.col) + f64::from(off(dx1));
    let y1 = sheet.row_top(cell.row) + f64::from(off(dy1));
    let x2 = sheet.col_left(col(c2)) + f64::from(off(dx2));
    let y2 = sheet.row_top(row(r2)) + f64::from(off(dy2));
    // The elements are there when the object does *not* move (size) with its cells.
    let mode = match (element_range(shape, "MoveWithCells").is_none(), element_range(shape, "SizeWithCells").is_none()) {
        (_, true) => AnchorMode::MoveAndSize,
        (true, false) => AnchorMode::MoveOnly,
        _ => AnchorMode::Absolute,
    };
    Ok(Some(Anchor {
        cell,
        dx: off(dx1),
        dy: off(dy1),
        width: (x2 - x1).clamp(1.0, 10_000.0) as f32,
        height: (y2 - y1).clamp(1.0, 10_000.0) as f32,
        mode,
    }))
}

/// The anchors of the kept `<controls>`/`<oleObjects>` XML: one per `<anchor>` with `from`/`to`
/// markers.
fn element_anchors(xml: &str, sheet: &Sheet) -> Result<Vec<(usize, Anchor)>, KeptAnchorError> {
    let mut out = Vec::new();
    let mut from = 0;
    let mut index = 0;
    while let Some(element) = find_element(xml, "anchor", &mut from) {
        let ordinal = index;
        index += 1;
        let inner = xml.get(element.content.0..element.content.1).ok_or(KeptAnchorError::MalformedAnchor)?;
        let (Some(from_range), Some(to_range)) = (element_range(inner, "from"), element_range(inner, "to")) else {
            continue;
        };
        let (cell, dx, dy) = marker(inner.get(from_range.0..from_range.1).ok_or(KeptAnchorError::MalformedAnchor)?);
        let (to, tdx, tdy) = marker(inner.get(to_range.0..to_range.1).ok_or(KeptAnchorError::MalformedAnchor)?);
        let x1 = sheet.col_left(cell.col) + f64::from(dx);
        let y1 = sheet.row_top(cell.row) + f64::from(dy);
        let x2 = sheet.col_left(to.col) + f64::from(tdx);
        let y2 = sheet.row_top(to.row) + f64::from(tdy);
        let move_cells = attribute(element.tag, "moveWithCells").is_some_and(truthy);
        let size_cells = attribute(element.tag, "sizeWithCells").is_some_and(truthy);
        let mode = match (move_cells, size_cells) {
            (_, true) => AnchorMode::MoveAndSize,
            (true, false) => AnchorMode::MoveOnly,
            _ => AnchorMode::Absolute,
        };
        out.push((
            ordinal,
            Anchor { cell, dx, dy, width: (x2 - x1).clamp(1.0, 10_000.0) as f32, height: (y2 - y1).clamp(1.0, 10_000.0) as f32, mode },
        ));
    }
    Ok(out)
}

/// A DrawingML `from`/`to` marker: the cell and its offsets in pixels (stored in EMU).
fn marker(text: &str) -> (CellRef, f32, f32) {
    let number = |local: &str| element_range(text, local).and_then(|(a, b)| text.get(a..b)?.trim().parse::<i64>().ok());
    let col = number("col").unwrap_or(0).clamp(0, MAX_COLS as i64 - 1) as u32;
    let row = number("row").unwrap_or(0).clamp(0, MAX_ROWS as i64 - 1) as u32;
    (CellRef::new(row, col), emu_to_px(number("colOff")).max(0.0), emu_to_px(number("rowOff")).max(0.0))
}

fn emu_to_px(v: Option<i64>) -> f32 {
    v.map(|e| (e as f64 / EMU_PER_PX).clamp(-1e7, 1e7) as f32).unwrap_or(0.0)
}

fn vml_values(sheet: &Sheet, anchor: &Anchor) -> [i64; 8] {
    let x1 = sheet.col_left(anchor.cell.col) + f64::from(anchor.dx.max(0.0));
    let y1 = sheet.row_top(anchor.cell.row) + f64::from(anchor.dy.max(0.0));
    let (to, tdx, tdy) = cell_at(sheet, x1 + f64::from(anchor.width.max(0.0)), y1 + f64::from(anchor.height.max(0.0)));
    [
        i64::from(anchor.cell.col),
        i64::from(anchor.dx.round() as i32),
        i64::from(anchor.cell.row),
        i64::from(anchor.dy.round() as i32),
        i64::from(to.col),
        i64::from(tdx.round() as i32),
        i64::from(to.row),
        i64::from(tdy.round() as i32),
    ]
}

fn marker_values(sheet: &Sheet, anchor: &Anchor) -> (Marker, Marker) {
    let x1 = sheet.col_left(anchor.cell.col) + f64::from(anchor.dx.max(0.0));
    let y1 = sheet.row_top(anchor.cell.row) + f64::from(anchor.dy.max(0.0));
    let (to, tdx, tdy) = cell_at(sheet, x1 + f64::from(anchor.width.max(0.0)), y1 + f64::from(anchor.height.max(0.0)));
    let emu = |px: f32| (f64::from(px.max(0.0)) * EMU_PER_PX).round() as i64;
    ((anchor.cell.col, emu(anchor.dx), anchor.cell.row, emu(anchor.dy)), (to.col, emu(tdx), to.row, emu(tdy)))
}

fn cell_at(sheet: &Sheet, x: f64, y: f64) -> (CellRef, f32, f32) {
    let col = sheet.col_at(x);
    let row = sheet.row_at(y);
    (CellRef::new(row, col), (x - sheet.col_left(col)) as f32, (y - sheet.row_top(row)) as f32)
}

fn style_position(sheet: &Sheet, anchor: &Anchor) -> [(&'static str, String); 4] {
    let x = sheet.col_left(anchor.cell.col) + f64::from(anchor.dx.max(0.0));
    let y = sheet.row_top(anchor.cell.row) + f64::from(anchor.dy.max(0.0));
    let pt = |px: f64| px * 0.75;
    [
        ("margin-left", format!("{:.2}pt", pt(x))),
        ("margin-top", format!("{:.2}pt", pt(y))),
        ("width", format!("{:.2}pt", pt(f64::from(anchor.width.max(0.0))))),
        ("height", format!("{:.2}pt", pt(f64::from(anchor.height.max(0.0))))),
    ]
}

fn rewrite_style(shape: &str, values: &[(&str, String)]) -> String {
    let Some((from, to)) = style_range(shape) else { return shape.to_string() };
    let style = &shape[from..to];
    let mut parts: Vec<String> = style.split(';').map(str::to_string).collect();
    for (key, value) in values {
        for part in &mut parts {
            let trimmed = part.trim_start();
            if trimmed.strip_prefix(*key).is_some_and(|rest| rest.starts_with(':')) {
                *part = format!("{key}:{value}");
            }
        }
    }
    let style = parts.join(";");
    let mut out = String::with_capacity(shape.len());
    out.push_str(&shape[..from]);
    out.push_str(&style);
    out.push_str(&shape[to..]);
    out
}

fn style_range(shape: &str) -> Option<(usize, usize)> {
    let head_end = shape.find('>')?;
    let head = &shape[..head_end];
    let at = head.find("style=")?;
    let after = at + "style=".len();
    let quote = head.get(after..)?.chars().next()?;
    if quote != '"' && quote != '\'' {
        return None;
    }
    let start = after + quote.len_utf8();
    let end = head.get(start..)?.find(quote)? + start;
    Some((start, end))
}

fn anchor_numbers(text: &str) -> Result<[i64; 8], KeptAnchorError> {
    let mut out = [0i64; 8];
    let mut count = 0;
    for part in text.split(',') {
        if count == out.len() {
            break;
        }
        out[count] = part.trim().parse().map_err(|_| KeptAnchorError::MalformedAnchor)?;
        count += 1;
    }
    if count != out.len() {
        return Err(KeptAnchorError::MalformedAnchor);
    }
    Ok(out)
}

fn truthy(value: &str) -> bool {
    matches!(value.trim(), "1" | "true" | "on" | "t" | "True")
}

/// The `name="value"` or `name='value'` attribute of a start tag.
fn attribute<'a>(tag: &'a str, name: &str) -> Option<&'a str> {
    let mut from = 0;
    while let Some(at) = tag.get(from..)?.find(name) {
        let at = from + at;
        let before_ok = at == 0 || tag.as_bytes().get(at - 1).is_some_and(|c| c.is_ascii_whitespace());
        let after = tag.get(at + name.len()..)?;
        let Some(rest) = after.strip_prefix('=') else {
            from = at + name.len();
            if !before_ok {
                continue;
            }
            return None;
        };
        if !before_ok {
            from = at + name.len();
            continue;
        }
        let quote = rest.chars().next()?;
        if quote != '"' && quote != '\'' {
            return None;
        }
        let value = rest.get(quote.len_utf8()..)?;
        let end = value.find(quote)?;
        return value.get(..end);
    }
    None
}

/// An element found in raw XML: its start offset, end offset (after the closing tag), the whole
/// start tag and the content range.
struct Element<'a> {
    start: usize,
    end: usize,
    tag: &'a str,
    content: (usize, usize),
}

/// The next element with local name `local` at or after `from`, advancing `from` past it.
fn find_element<'a>(text: &'a str, local: &str, from: &mut usize) -> Option<Element<'a>> {
    let mut at = *from;
    while let Some(lt) = text.get(at..)?.find('<') {
        let start = at + lt;
        let rest = text.get(start + 1..)?;
        if rest.starts_with('/') || rest.starts_with('!') || rest.starts_with('?') {
            at = start + 1;
            continue;
        }
        let name_end = rest.find(|c: char| c.is_whitespace() || c == '>' || c == '/')?;
        let name = rest.get(..name_end)?;
        let local_name = name.rsplit(':').next().unwrap_or(name);
        if local_name != local {
            at = start + 1;
            continue;
        }
        let head_end = start + 1 + rest.find('>')?;
        let tag = text.get(start..=head_end)?;
        *from = head_end + 1;
        if tag.ends_with("/>") {
            return Some(Element { start, end: head_end + 1, tag, content: (head_end + 1, head_end + 1) });
        }
        let close = format!("</{name}>");
        let content_end = text.get(head_end + 1..)?.find(&close)? + head_end + 1;
        let end = content_end + close.len();
        *from = end;
        return Some(Element { start, end, tag, content: (head_end + 1, content_end) });
    }
    None
}

/// The content byte range of the first element with local name `local` in `text`.
fn element_range(text: &str, local: &str) -> Option<(usize, usize)> {
    let mut from = 0;
    find_element(text, local, &mut from).map(|element| element.content)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_attribute_is_read_from_its_own_name() {
        let tag = r#"<anchor moveWithCells="1" sizeWithCells="0">"#;
        assert_eq!(attribute(tag, "moveWithCells"), Some("1"));
        assert_eq!(attribute(tag, "sizeWithCells"), Some("0"));
        assert_eq!(attribute(tag, "cells"), None);
    }

    #[test]
    fn a_style_property_is_replaced_in_place() {
        let shape = r#"<v:shape id="s" style="position:absolute;margin-left:10pt;width:5pt"/>"#;
        let out = rewrite_style(shape, &[("margin-left", "20pt".into()), ("height", "7pt".into())]);
        assert!(out.contains("margin-left:20pt"));
        assert!(out.contains("width:5pt"), "other properties stay");
        assert!(!out.contains("height:7pt"), "absent properties are not added");
    }
}
