//! Other participants on the sheet (the `collab` feature): a coloured frame on the cell they are
//! at, nothing for a peer on another sheet or a peer that left, the link's state in the status
//! bar, and a viewer that sees the frames without being able to write.

use egui::{Shape, vec2};
use egui_kittest::kittest::Queryable;
use gridcraft_engine::Session;
use gridcraft_engine::core::CellRef;
use gridcraft_ui_egui::collab::{Access, Expiry, Notice, NoticeKind, Participant, Share, ShareLink, View, peer_color};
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
        join: None,
        stale: false,
        notice: None,
        dismiss_notice: false,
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

#[test]
fn the_share_panel_asks_for_a_lifetime_and_can_end_the_link() {
    let mut h = harness("ann", Access::Edit, vec![]);
    h.state_mut().collab.as_mut().unwrap().open = true;
    h.run_steps(2);

    // The panel owns the lifetime choice; the shell reads it when the mint happens.
    h.get_by_label("in an hour").click();
    h.run_steps(2);
    assert_eq!(h.state().collab.as_ref().unwrap().share.expires, Expiry::Hour, "the choice is the next mint's lifetime");

    // A button only asks: the shell performs the mint on its own tick.
    h.get_by_label("Invite to view").click();
    h.run_steps(2);
    assert_eq!(h.state().collab.as_ref().unwrap().share.pending, Some(Access::View), "the panel asks, the shell mints");
    assert!(h.state().collab.as_ref().unwrap().share.link.is_none(), "the panel shows only what the shell reported");

    // The shell reports the minted link: the panel shows it and can end it.
    {
        let share = &mut h.state_mut().collab.as_mut().unwrap().share;
        share.pending = None;
        share.link = Some(link("invite-1"));
    }
    h.run_steps(2);
    assert!(h.query_by_label("Copy invite link").is_some(), "a minted link can be copied");
    h.get_by_label("End the link").click();
    h.run_steps(2);
    assert_eq!(h.state().collab.as_ref().unwrap().share.end_pending.as_deref(), Some("invite-1"), "ending names the invite the shell minted");

    // An ended link disappears from the panel; the panel says it is gone instead.
    {
        let share = &mut h.state_mut().collab.as_mut().unwrap().share;
        share.end_pending = None;
        share.link = None;
        share.ended = true;
    }
    h.run_steps(2);
    assert!(h.query_by_label("The link is ended.").is_some());
    assert!(h.query_by_label("Copy invite link").is_none(), "an ended link is not offered again");
}

/// The 8×8 swatch beside a participant's name in the panel, in their colour.
fn swatch(h: &Harness, color: egui::Color32) -> Option<egui::Rect> {
    h.output().shapes.iter().find_map(|clipped| match &clipped.shape {
        Shape::Rect(r) if r.fill == color && r.rect.width() == 8.0 && r.rect.height() == 8.0 => Some(r.rect),
        _ => None,
    })
}

#[test]
fn the_panel_lists_the_rooms_peers_with_their_roles_and_colours() {
    let mut h = harness(
        "ann",
        Access::Edit,
        vec![
            participant("ann", "A1", "Sheet1"),
            Participant { name: "bob".into(), access: Access::Edit, at: Some("C4".into()), sheet: Some("Sheet1".into()) },
            Participant { name: "cy".into(), access: Access::View, at: None, sheet: Some("Sheet1".into()) },
        ],
    );
    h.state_mut().collab.as_mut().unwrap().open = true;
    h.run_steps(3);

    // Every peer is named with the role the relay gave them, this client is marked, and the
    // swatch beside each name is the colour of that peer's frame on the sheet.
    assert!(h.query_by_label("ann").is_some());
    assert!(h.query_by_label("bob").is_some());
    assert!(h.query_by_label("cy").is_some());
    assert!(h.query_by_label("(you)").is_some(), "the local row says which one is this window");
    assert_eq!(h.query_all_by_label("Edit").count(), 2, "ann and bob are editors");
    assert_eq!(h.query_all_by_label("View").count(), 1, "cy joined as a viewer");
    assert!(swatch(&h, peer_color("bob")).is_some(), "bob's swatch keeps the colour of his frame");
    assert!(swatch(&h, peer_color("ann")).is_some());
}

#[test]
fn a_down_link_keeps_the_last_known_room_marked_stale() {
    let mut h = harness("ann", Access::Edit, vec![participant("ann", "A1", "Sheet1"), participant("bob", "C4", "Sheet1")]);
    h.state_mut().collab.as_mut().unwrap().open = true;
    h.run_steps(2);
    assert!(h.query_by_label("bob").is_some());

    // The shell's tick failed: the link is down, the relay is not asked, and the roster it had
    // is what the panel still shows, marked as last known instead of emptied.
    {
        let view = h.state_mut().collab.as_mut().unwrap();
        view.connected = false;
        view.stale = true;
    }
    h.run_steps(3);
    assert!(h.query_by_label("Not connected to the live room.").is_some());
    assert!(h.query_by_label("bob").is_some(), "the peers stay listed while the link is down");
    assert!(h.query_by_label("Showing the room as it was when the link dropped.").is_some());
    assert!(swatch(&h, peer_color("bob")).is_some(), "the roster keeps each peer's colour");
}

#[test]
fn a_link_notice_survives_ticks_and_the_user_can_dismiss_it() {
    let mut h = harness("ann", Access::Edit, vec![participant("bob", "C4", "Sheet1")]);
    let text = "The live link dropped. Your edits stay in this window and sync when it returns.";
    h.state_mut().collab.as_mut().unwrap().notice = Some(Notice { kind: NoticeKind::Lost, text: text.into() });
    h.run_steps(5);
    assert!(h.query_by_label(text).is_some(), "the notice outlives the tick that raised it");

    h.get_by_label("Dismiss").click();
    h.run_steps(2);
    let view = h.state().collab.as_ref().unwrap();
    assert!(view.dismiss_notice, "the panel asks the shell to drop the notice");
    assert!(view.notice.is_none(), "the notice is gone from this window");
}

/// The link the shell would report back for a mint.
fn link(id: &str) -> ShareLink {
    ShareLink { access: Access::View, url: format!("gridcraft://live/room?relay=ws://relay/&invite=key-{id}"), id: id.into() }
}
