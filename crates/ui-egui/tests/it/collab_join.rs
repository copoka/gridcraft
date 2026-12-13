//! The guest entry for a shared link (the `collab` feature): the link a window was opened with,
//! the button the shell consumes, the relay's reason on a dead link, and the sheet staying
//! editable until a room is actually joined.

use egui::accesskit::Role;
use egui::vec2;
use egui_kittest::kittest::Queryable;
use gridcraft_engine::Session;
use gridcraft_ui_egui::SheetApp;
use gridcraft_ui_egui::collab::{Access, Join, Share, View};

type Harness = egui_kittest::Harness<'static, SheetApp>;

fn link() -> String {
    "gridcraft://live/room?relay=ws://relay/&invite=key-1".to_owned()
}

/// A view carrying only a link: no room has been joined, so `connected` is false and the
/// participant panel is closed.
fn link_view(link: String, pending: bool, error: Option<&str>) -> View {
    View {
        document: String::new(),
        me: "Guest".into(),
        access: Access::View,
        connected: false,
        version: 0,
        participants: Vec::new(),
        open: false,
        share: Share::default(),
        conversation: None,
        join: Some(Join { link, pending, error: error.map(str::to_owned), ended: false }),
        stale: false,
        notice: None,
        dismiss_notice: false,
    }
}

fn harness(view: View) -> Harness {
    let mut session = Session::new();
    session.new_workbook();
    let mut app = crate::common::app(session);
    app.collab = Some(view);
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

/// A window started with no link at all: no `collab` view, so the sheet is an ordinary
/// single-user workbook until the user asks to join one.
fn bare() -> Harness {
    let mut session = Session::new();
    session.new_workbook();
    let app = crate::common::app(session);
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

#[test]
fn the_share_menu_opens_the_join_surface_without_a_link() {
    let mut h = bare();
    assert!(h.state().collab.is_none(), "a window with no link has no room surface");

    h.get_by_label("Share").click();
    h.run_steps(2);
    h.get_by_label("Join a Shared Link…").click();
    h.run_steps(3);

    let view = h.state().collab.as_ref().expect("the menu opens the guest surface");
    let join = view.join.as_ref().expect("a join surface, not a room");
    assert!(join.link.is_empty(), "the menu needs no link to open the field");
    assert!(!view.in_room(), "the sheet is still the user's own");
    assert!(h.query_by_label("Open a shared link").is_some(), "the entry surface is drawn");
}

#[test]
fn a_link_opened_from_the_menu_asks_the_shell_and_a_dead_link_says_why() {
    let mut h = bare();
    h.state_mut().run("ui.collabJoin", serde_json::json!({})).expect("the menu command");
    h.run_steps(2);

    // A pasted link is what the shell consumes: the surface only asks.
    h.state_mut().collab.as_mut().unwrap().join.as_mut().unwrap().link = link();
    h.run_steps(2);
    h.get_by_label("Join the room").click();
    h.run_steps(2);
    assert!(h.state().collab.as_ref().unwrap().join.as_ref().unwrap().pending, "the surface asks, the shell joins");

    // The shell reports a refusal back onto the same surface: an expired and a revoked key are
    // both the relay's own reason, not a silent single-user window.
    for reason in ["the invite has expired", "the invite was revoked"] {
        h.state_mut().collab.as_mut().unwrap().join.as_mut().unwrap().error = Some(reason.to_owned());
        h.run_steps(2);
        assert!(h.query_by_label(reason).is_some(), "the reason is drawn: {reason}");
    }
}

#[test]
fn a_link_surface_names_the_link_and_asks_the_shell_to_join() {
    let mut h = harness(link_view(link(), false, None));
    assert!(h.query_by_label("Open a shared link").is_some(), "the entry surface is drawn for a link");
    let field =
        h.get_all_by_role(Role::TextInput).find(|node| node.value().as_deref() == Some(link().as_str())).expect("the link is in an editable field");
    assert_eq!(field.value().as_deref(), Some(link().as_str()), "the link is shown, editable and copyable");

    // A button only asks: the shell performs the dial and the redemption on its next tick.
    h.get_by_label("Join the room").click();
    h.run_steps(2);
    assert!(h.state().collab.as_ref().unwrap().join.as_ref().unwrap().pending, "the surface asks, the shell joins");
}

#[test]
fn a_refused_link_shows_the_relay_reason_instead_of_a_room() {
    let h = harness(link_view(link(), false, Some("the invite has expired")));
    assert!(h.query_by_label("the invite has expired").is_some(), "an expired link says why");
    assert!(h.query_by_label("the invite was revoked").is_none());
    let app = h.state();
    assert!(!app.collab.as_ref().unwrap().connected, "a refused link is not a live room");

    let revoked = harness(link_view(link(), false, Some("the invite was revoked")));
    assert!(revoked.query_by_label("the invite was revoked").is_some(), "a revoked link says why");
}

#[test]
fn a_link_surface_does_not_gate_the_users_own_sheet() {
    let mut h = harness(link_view(link(), false, None));
    h.get_by_label("Join the room").click();
    h.run_steps(2);
    assert!(h.state().collab.as_ref().unwrap().join.as_ref().unwrap().pending, "the click asks the shell");

    // Editing before the room is joined is the user's own document, not a viewer's: the link's
    // access is unknown until the relay answers.
    let app = h.state_mut();
    app.begin_edit(Some("42".into()), false);
    assert!(app.commit_edit(0, 0, false, false), "the sheet stays editable until a room is joined");

    // The status bar draws no room state for a link that is not a room yet.
    assert!(h.query_by_label("Reconnecting…").is_none(), "a joining window is not a reconnecting room");
}

#[test]
fn a_closed_link_surface_is_not_a_room() {
    // The user closed the link window: no link, no room, no document. The sheet is the user's own
    // again and the status bar claims nothing, even before the shell drops the view.
    let mut view = link_view(link(), false, None);
    view.join = None;
    let mut h = harness(view);
    assert!(h.query_by_label("Open a shared link").is_none(), "a closed surface draws nothing");
    assert!(h.query_by_label("Reconnecting…").is_none(), "a closed surface is not a down room");
    let app = h.state_mut();
    app.begin_edit(Some("7".into()), false);
    assert!(app.commit_edit(0, 0, false, false), "the user's own sheet stays editable after closing a link");
}

#[test]
fn a_revoked_grant_closes_the_room_and_keeps_the_users_copy() {
    // The shell reports a stay that ended mid-room: the grant was revoked. The surface says so,
    // offers no dead link again, and the document the room last showed is the user's own — the
    // sheet stays editable and the reason is the relay's.
    let mut view = link_view(link(), false, Some("revoked: the invite's grant was revoked"));
    view.join.as_mut().expect("a link surface").ended = true;
    let mut h = harness(view);
    assert!(h.query_by_label("The room is closed").is_some(), "the panel says the room is closed");
    assert!(h.query_by_label("revoked: the invite's grant was revoked").is_some(), "the relay's reason is shown");
    assert!(h.query_by_label("Join the room").is_none(), "the dead link is not offered again");
    assert!(
        h.query_by_label("Your copy of the document stays open; save it to keep your changes.").is_some(),
        "the adopted document is named as the user's copy"
    );

    let app = h.state_mut();
    app.begin_edit(Some("42".into()), false);
    assert!(app.commit_edit(0, 0, false, false), "the adopted document stays editable after the room closed");

    h.get_by_label("Close").click();
    h.run_steps(2);
    assert!(h.state().collab.as_ref().expect("the view").join.is_none(), "closing the closed room ends the surface");
    assert!(h.query_by_label("The room is closed").is_none());
}

#[test]
fn a_joined_room_replaces_the_link_surface() {
    let mut h = harness(link_view(link(), false, None));
    // The shell reports the room back: the link surface is gone and the panel is the room's.
    {
        let view = h.state_mut().collab.as_mut().unwrap();
        view.document = "room".into();
        view.connected = true;
        view.open = true;
        view.access = Access::View;
        view.join = None;
    }
    h.run_steps(2);
    assert!(h.query_by_label("Open a shared link").is_none(), "a joined room draws no link surface");
    assert!(h.query_by_label("You can view this live document but not edit it.").is_some(), "the room's access is the grant's");
}
