//! Other participants' places on the active sheet (the `collab` feature).
//!
//! The room reports each peer's sheet and the cell or range they are at; the grid draws their
//! frame in the peer's own colour, with their name on the top-left corner. Only the active sheet
//! is drawn, so a peer working on another sheet leaves no frame here, and a peer that leaves the
//! room simply stops being listed. A view-only client draws the same frames: watching is not
//! editing.

use super::geo::Geo;
use super::selection::{outline_bands, range_in_pane};
use super::{Color32, FontId, Painter, Rect, Sheet, pos2, vec2};
use crate::collab::View;

/// Draw every peer that is on `sheet`, inside the pane `rows` x `cols` and the painter's clip.
pub(crate) fn paint_peers(painter: &Painter, geo: &Geo, sheet: &Sheet, view: &View, rows: (u32, u32), cols: (u32, u32)) {
    for peer in view.participants.iter().filter(|peer| peer.name != view.me) {
        // A place does not name its sheet, so a peer whose sheet is unknown or elsewhere is not
        // drawn here at all.
        if peer.sheet.as_deref() != Some(sheet.name.as_str()) {
            continue;
        }
        let Some(place) = peer.place() else { continue };
        if !range_in_pane(place, rows, cols) {
            continue;
        }
        let rect = geo.range_rect(sheet, place);
        let color = peer.color();
        // Sides as narrow bands: a range taller than the viewport keeps its precision in the
        // tessellator (see `outline_bands`).
        for side in outline_bands(rect.expand(1.0), 2.0, painter.clip_rect()) {
            painter.rect_filled(side, 0.0, color);
        }
        // The name rides the frame's top-left corner: above it when there is room, else inside.
        let galley = painter.layout_no_wrap(peer.name.clone(), FontId::proportional(11.0), Color32::WHITE);
        let size = galley.size() + vec2(6.0, 2.0);
        let clip = painter.clip_rect();
        let top = if rect.top() - size.y >= clip.top() { rect.top() - size.y } else { rect.top() + 2.0 };
        let tag = Rect::from_min_size(pos2(rect.left(), top), size);
        if tag.intersects(clip) {
            painter.rect_filled(tag, 2.0, color);
            painter.galley(tag.min + vec2(3.0, 1.0), galley, color);
        }
    }
}
