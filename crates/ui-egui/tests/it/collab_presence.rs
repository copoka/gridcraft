//! Other participants on the sheet (the `collab` feature): a coloured frame on the cell they are
//! at, nothing for a peer on another sheet or a peer that left, the link's state in the status
//! bar, and a viewer that sees the frames without being able to write.

use egui::{Shape, vec2};
use egui_kittest::kittest::Queryable;
use gridcraft_engine::Session;
use gridcraft_engine::core::CellRef;
use gridcraft_ui_egui::collab::{Access, Participant, Share, View, peer_color};
use gridcraft_ui_egui::{SheetApp, grid::Geo};
use serde_json::json;

type Harness = egui_kittest::Harness<'static, SheetApp>;

fn participant(name: &str, at: &str, sheet: &str) -> Participant {
    Participant { name: name.into(), access: Access::Edit, at: Some(at.into()), sheet: Some(sheet.into()) }
}

fn view(me: &str, access: Access, participants: Vec<Participant>) -> View {
    View {
        document: "room".into(),
        me: me.into(),
        access,
        connected: true,
        version: 0,
        participants,
        open: false,
        share: Share::default(),
        conversation: None,
    }
}

/// A blank workbook in the usual 1200×800 harness, with the room's view already in place.
fn harness(me: &str, access: Access, participants: Vec<Participant>) -> Harness {
    let mut session = Session::new();
    session.new_workbook();
    let mut app = crate::common::app(session);
    app.collab = Some(view(me, access, participants));
    let mut h = crate::common::builder().with_size(vec2(1200.0, 800.0)).build_ui_state(
        |ui, app: &mut SheetApp| {
            app.logic(ui.ctx());
            app.ui(ui);
        },
        app,
    );
    h.run_steps(4);
    h
}

/// The thin bands painted in `color`: a peer's frame sides, without their name tag.
fn frame_bands(h: &Harness, color: egui::Color32) -> Vec<egui::Rect> {
    h.output()
        .shapes
        .iter()
        .filter_map(|clipped| match &clipped.shape {
            Shape::Rect(r) if r.fill == color && (r.rect.width() <= 3.0 || r.rect.height() <= 3.0) => Some(r.rect),
            _ => None,
        })
        .collect()
}

fn cell_rect(h: &Harness, at: &str) -> egui::Rect {
    let app = h.state();
    let sheet = app.session.active().unwrap().wb.active().unwrap();
    let geo = Geo::new(sheet, app.grid.rect.unwrap(), app.view().scroll);
    geo.cell_rect(sheet, CellRef::parse(at).unwrap())
}

fn near(left: f32, right: f32) -> bool {
    (left - right).abs() < 1.5
}

#[test]
fn a_peer_frame_sits_on_their_cell() {
    let h = harness("ann", Access::Edit, vec![participant("bob", "C4", "Sheet1")]);
    let color = peer_color("bob");
    let bands = frame_bands(&h, color);
    assert_eq!(bands.len(), 4, "four sides, in bob's own colour: {bands:?}");
    let cell = cell_rect(&h, "C4");
    let (left, right) =
        (bands.iter().map(|r| r.left()).fold(f32::INFINITY, f32::min), bands.iter().map(|r| r.right()).fold(f32::NEG_INFINITY, f32::max));
    let (top, bottom) =
        (bands.iter().map(|r| r.top()).fold(f32::INFINITY, f32::min), bands.iter().map(|r| r.bottom()).fold(f32::NEG_INFINITY, f32::max));
    assert!(near(left, cell.left() - 2.0) && near(right, cell.right() + 2.0), "the sides span the cell: {left}..{right} vs {:?}", cell);
    assert!(near(top, cell.top() - 2.0) && near(bottom, cell.bottom() + 2.0), "the sides span the cell: {top}..{bottom} vs {:?}", cell);
    // The name tag is drawn in the same colour, above the frame when there is room.
    let tag = h.output().shapes.iter().find_map(|clipped| match &clipped.shape {
        Shape::Rect(r) if r.fill == color && r.rect.height() > 3.0 && r.rect.width() > 3.0 => Some(r.rect),
        _ => None,
    });
    let tag = tag.expect("bob's name rides the frame");
    assert!(near(tag.left(), cell.left()), "the tag starts at the frame's left side: {tag:?}");
    assert!(tag.bottom() <= cell.top() + 1.0, "the tag sits above the cell: {tag:?} vs {:?}", cell);
}

#[test]
fn another_sheet_shows_no_frame() {
    let mut h = harness("ann", Access::Edit, vec![participant("bob", "C4", "Sheet1")]);
    let color = peer_color("bob");
    assert!(!frame_bands(&h, color).is_empty());
    // A peer whose sheet is another one is not drawn on this sheet at all.
    h.state_mut().collab.as_mut().unwrap().participants = vec![participant("bob", "C4", "Summary")];
    h.run_steps(2);
    assert!(frame_bands(&h, color).is_empty(), "a peer on another sheet draws nothing");
    // Switching this client to a sheet the peer is not on hides the frame the same way.
    h.state_mut().collab.as_mut().unwrap().participants = vec![participant("bob", "C4", "Sheet1")];
    h.state_mut().session.execute("home.insertSheet", json!({"name": "Summary"})).unwrap();
    h.state_mut().session.execute("sheet.activate", json!({"sheet": "Summary"})).unwrap();
    h.run_steps(2);
    assert!(frame_bands(&h, color).is_empty(), "the frame belongs to the sheet the peer is on");
    // Back on bobs sheet the frame is there again.
    h.state_mut().session.execute("sheet.activate", json!({"sheet": "Sheet1"})).unwrap();
    h.run_steps(2);
    assert!(!frame_bands(&h, color).is_empty());
}

#[test]
fn a_peer_that_leaves_takes_the_frame_with_them() {
    let mut h = harness("ann", Access::Edit, vec![participant("bob", "C4", "Sheet1"), participant("cy", "E6", "Sheet1")]);
    assert_eq!(frame_bands(&h, peer_color("bob")).len(), 4);
    assert_eq!(frame_bands(&h, peer_color("cy")).len(), 4);
    // The shell refreshes the list every tick; a peer the relay no longer reports is gone.
    h.state_mut().collab.as_mut().unwrap().participants.retain(|peer| peer.name != "bob");
    h.run_steps(2);
    assert!(frame_bands(&h, peer_color("bob")).is_empty(), "bob left the room");
    assert_eq!(frame_bands(&h, peer_color("cy")).len(), 4, "the peer still here keeps their frame");
}

#[test]
fn a_viewer_sees_the_frames_but_cannot_write() {
    let mut h = harness("ann", Access::View, vec![participant("bob", "C4", "Sheet1")]);
    assert_eq!(frame_bands(&h, peer_color("bob")).len(), 4, "a viewer sees where the others are");
    let refused = h.state_mut().run("cell.set", json!({"cell": "A1", "input": "7"})).unwrap_err();
    assert!(refused.contains("not edit"), "the gate names the view-only room: {refused}");
    // View commands still pass, so the viewer can look around.
    assert!(h.state_mut().run("view.zoom", json!({"percent": 120})).is_ok());
}

#[test]
fn the_status_bar_names_the_live_room_or_the_reconnect() {
    let mut h = harness("ann", Access::Edit, vec![]);
    assert!(h.query_by_label("Live · v0").is_some(), "a live room shows its version");
    h.state_mut().collab.as_mut().unwrap().connected = false;
    h.run_steps(2);
    assert!(h.query_by_label("Reconnecting…").is_some(), "a down link says so");
    assert!(h.query_by_label("Live · v0").is_none());
}
