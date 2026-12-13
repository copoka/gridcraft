//! Live-room surface for the `collab` feature: the participant panel and the view-only gate.
//!
//! The session itself belongs to the app shell (`apps/gridcraft`), because the room feeds and
//! pumps a `craft_live::Session` on the app's own tick. This module is the thin UI half: it draws
//! what the shell reports and refuses a document-changing command while the room says this client
//! may watch but not write. Without the feature the app has no room, no panel and no gate, so the
//! single-user behaviour is unchanged.

use super::{SheetApp, i18n, theme};

/// What this client may do in the room, as the relay granted it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Access {
    Edit,
    Comment,
    View,
}

impl Access {
    fn label(self) -> &'static str {
        match self {
            Access::Edit => "Edit",
            Access::Comment => "Comment",
            Access::View => "View",
        }
    }
}

/// Somebody in the room: the relay's display name, role and (when known) the place they are at.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Participant {
    pub name: String,
    pub access: Access,
    /// The cell or range they are at, when the shell reported one.
    pub at: Option<String>,
    /// The sheet they say they are looking at, when they have announced one. A place alone does
    /// not name its sheet, so a peer with no sheet is not drawn on any sheet.
    pub sheet: Option<String>,
}

impl Participant {
    /// The place this participant is at, as a range the grid can draw; `None` when they reported
    /// no cell (an unknown name, or a viewport top).
    pub fn place(&self) -> Option<gridcraft_engine::core::RangeRef> {
        gridcraft_engine::core::RangeRef::parse(self.at.as_deref()?)
    }

    /// This participant's colour, as the panel's swatch and their frame on the sheet.
    pub fn color(&self) -> egui::Color32 {
        peer_color(&self.name)
    }
}

/// The colour one participant's frame is drawn in on the sheet and beside their name in the
/// panel: a fixed palette keyed by the name, so every client gives the same peer the same colour.
/// The hues stay clear of the selection's blue and read on the white sheet.
pub fn peer_color(name: &str) -> egui::Color32 {
    let palette = [
        egui::Color32::from_rgb(0xC2, 0x53, 0x0C),
        egui::Color32::from_rgb(0x0E, 0x7A, 0x57),
        egui::Color32::from_rgb(0x6D, 0x28, 0xD9),
        egui::Color32::from_rgb(0xB9, 0x1C, 0x1C),
        egui::Color32::from_rgb(0x0F, 0x76, 0x6E),
        egui::Color32::from_rgb(0xA2, 0x1C, 0xAF),
        egui::Color32::from_rgb(0x4D, 0x7C, 0x0F),
        egui::Color32::from_rgb(0x1E, 0x40, 0xAF),
    ];
    // FNV-1a: a name keeps its colour between runs and clients, unlike the default hasher.
    let hash = name.bytes().fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3));
    palette[(hash % palette.len() as u64) as usize]
}

/// How long a minted link stays redeemable. The panel offers the three choices; the shell turns
/// the choice into an absolute expiry at the moment it mints, so a link minted yesterday can
/// still be shown with its deadline.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Expiry {
    #[default]
    Never,
    Hour,
    Day,
}

impl Expiry {
    /// The absolute expiry for a mint at `now_ms`; `None` for a link that never expires.
    pub fn at(self, now_ms: u64) -> Option<u64> {
        const HOUR: u64 = 60 * 60 * 1000;
        match self {
            Self::Never => None,
            Self::Hour => Some(now_ms.saturating_add(HOUR)),
            Self::Day => Some(now_ms.saturating_add(24 * HOUR)),
        }
    }
}

/// A minted invite the host can copy. The app composes the string (relay, room and one-time key);
/// the panel only shows it and offers the clipboard. `id` names the invite itself, which is what
/// ending the link needs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ShareLink {
    pub access: Access,
    pub url: String,
    pub id: String,
}

/// The host sharing surface's state. `pending` is set by a button and consumed by the app shell on
/// its next tick; `end_pending` asks the shell to end the link it minted; `link`, `ended` and
/// `error` are what the shell reported back.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Share {
    /// The lifetime the next mint asks for.
    pub expires: Expiry,
    pub pending: Option<Access>,
    /// An invite id the panel asked to end; the shell performs it on its next tick.
    pub end_pending: Option<String>,
    pub link: Option<ShareLink>,
    /// The last link was ended, so the panel says so instead of showing it again.
    pub ended: bool,
    pub error: Option<String>,
}

/// The guest entry surface: a share link this window was opened with, or one the user pasted, and
/// what the shell reported back. `pending` asks the shell to dial, redeem and join on its next
/// tick; `error` is the parser's refusal or the relay's own reason (expired, revoked, spent,
/// unknown key), so a dead link is never shown as a live room. `ended` marks the one refusal that
/// ends a stay already underway: the grant was revoked while the room was open, so the panel shows
/// the closed room (and that the document stays) instead of offering the dead link again.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Join {
    pub link: String,
    pub pending: bool,
    pub error: Option<String>,
    pub ended: bool,
}

/// How a room's link is doing, for the notice the shell raises when it changes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NoticeKind {
    /// The link dropped: the room is reconnecting and local edits wait in this window.
    Lost,
    /// The link came back and the room caught up.
    Back,
}

/// A link-state notice the shell carries across ticks. A drop is often repaired inside the tick
/// that saw it, so a notice drawn only from that tick would blink; the shell owns how long it
/// stays, the panel only draws it and asks to dismiss it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Notice {
    pub kind: NoticeKind,
    pub text: String,
}

/// A formula-bar commit the shell should carry on the room's lock-free text surface instead of
/// the ordered journal. The commit itself still runs its engine command locally; the shell drains
/// this queue on its own tick and enters the same string through `Texts`, then skips the ordered
/// feed for the address so the entry moves no version and takes no lock. A viewer or commenter
/// never queues one: the document command is refused before the commit returns.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TextEntry {
    /// One cell, as its formula-bar string.
    Cell { sheet: String, at: String, text: String },
    /// A tab-separated block over the selection (`range.fill`).
    Range { sheet: String, range: String, text: String },
}

/// One message in the room's conversation, as the relay reports it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChatMessage {
    pub author: String,
    pub body: String,
    pub at_ms: u64,
}

/// The conversation surface's state. Like [`Share`], a button sets `pending` and the app shell
/// performs the post on its next tick; the shell reports the messages and any error back.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Conversation {
    pub id: String,
    pub messages: Vec<ChatMessage>,
    pub draft: String,
    pub pending: Option<String>,
    pub error: Option<String>,
    pub open: bool,
}

/// The room as the app shell reports it, refreshed each tick. It carries no session: the panel
/// only draws, and the gate only reads `access`.
#[derive(Clone, Debug, PartialEq)]
pub struct View {
    pub document: String,
    pub me: String,
    pub access: Access,
    pub connected: bool,
    /// The ordered version the room is holding (`0` before the first change).
    pub version: u64,
    pub participants: Vec<Participant>,
    /// The user may close the panel with its ✕; the shell keeps the flag.
    pub open: bool,
    /// The host sharing surface (an editor only). The shell performs the mint a button asks for.
    pub share: Share,
    /// The room's conversation when the backend has one; `None` draws no conversation surface.
    pub conversation: Option<Conversation>,
    /// The guest entry surface, when this window was opened with a share link or the user is
    /// joining one. `None` in a window that is not joining, so the sheet stays editable.
    pub join: Option<Join>,
    /// The participants are the last known roster: the link is down, so the list is what the room
    /// held when it dropped rather than a fresh relay snapshot.
    pub stale: bool,
    /// The link-state notice the shell carries across ticks (a drop or a reconnect).
    pub notice: Option<Notice>,
    /// The user dismissed the notice; the shell keeps it away until the link changes again.
    pub dismiss_notice: bool,
}

impl View {
    /// Whether this client may change the document.
    pub fn can_edit(&self) -> bool {
        self.access == Access::Edit
    }

    /// Whether the shell has a room behind this view. A view carrying only a link has none yet, so
    /// nothing about it may gate the document or claim a link state. A link surface the user closed
    /// keeps no document either, so it stops being a room without the shell's help.
    pub fn in_room(&self) -> bool {
        self.join.is_none() && !self.document.is_empty()
    }

    /// The join surface a menu item opens in a window that was not started with a link: an empty
    /// link field and no room behind it, so the sheet stays editable until the user asks to join.
    pub fn join_surface() -> View {
        View {
            document: String::new(),
            me: String::new(),
            access: Access::View,
            connected: false,
            version: 0,
            participants: Vec::new(),
            open: false,
            share: Share::default(),
            conversation: None,
            join: Some(Join::default()),
            stale: false,
            notice: None,
            dismiss_notice: false,
        }
    }
}

/// Whether a room opens its participant panel. A window with no room (a link surface, or nothing
/// yet) opens the panel as soon as a room exists; a room the user already has keeps their choice,
/// so closing the panel is not undone by the next tick.
pub fn panel_starts_open(previous: Option<&View>) -> bool {
    previous.is_none_or(|view| view.open || !view.in_room())
}

/// Draw the participant panel for this window's viewport.
pub fn panel(view: &mut View, ctx: &egui::Context) {
    if !view.open {
        return;
    }
    let language = i18n::current(ctx);
    let connected = view.connected;
    let document = view.document.clone();
    let version = view.version;
    let participants = view.participants.clone();
    let me = view.me.clone();
    let access = view.access;
    let stale = view.stale;
    let mut open = true;
    egui::Window::new(language.tr("Participants"))
        .id(egui::Id::unique("gridcraft-collab-participants"))
        .anchor(egui::Align2::RIGHT_TOP, egui::vec2(-12.0, 96.0))
        .resizable(false)
        .collapsible(true)
        .open(&mut open)
        .show(ctx, |ui| {
            if !connected {
                ui.label(language.tr("Not connected to the live room."));
            }
            ui.label(format!("{}: {document}", language.tr("Document")));
            ui.weak(format!("{} {version}", language.tr("version")));
            if stale && !participants.is_empty() {
                ui.weak(language.tr("Showing the room as it was when the link dropped."));
            }
            ui.separator();
            if participants.is_empty() {
                ui.label(language.tr("Only you are here."));
            }
            for participant in &participants {
                ui.horizontal(|ui| {
                    // The swatch is the colour of this peer's frame on the sheet.
                    let (swatch, _) = ui.allocate_exact_size(egui::vec2(8.0, 8.0), egui::Sense::hover());
                    ui.painter().rect_filled(swatch, 2.0, participant.color());
                    ui.label(&participant.name);
                    if participant.name == me {
                        ui.weak(format!("({})", language.tr("you")));
                    }
                    ui.weak(language.tr(participant.access.label()));
                    if let Some(at) = participant.at.as_deref().filter(|at| !at.is_empty()) {
                        ui.weak(at);
                    }
                });
            }
            if let Some(conversation) = view.conversation.as_mut() {
                ui.separator();
                if ui.button(language.tr("Conversation")).clicked() {
                    conversation.open = true;
                }
            }
            if access == Access::Edit {
                ui.separator();
                ui.label(language.tr("Share"));
                ui.horizontal(|ui| {
                    ui.weak(language.tr("Link ends:"));
                    ui.selectable_value(&mut view.share.expires, Expiry::Never, language.tr("never"));
                    ui.selectable_value(&mut view.share.expires, Expiry::Hour, language.tr("in an hour"));
                    ui.selectable_value(&mut view.share.expires, Expiry::Day, language.tr("in a day"));
                });
                ui.horizontal_wrapped(|ui| {
                    if ui.button(language.tr("Invite to view")).clicked() {
                        view.share.pending = Some(Access::View);
                    }
                    if ui.button(language.tr("Invite to comment")).clicked() {
                        view.share.pending = Some(Access::Comment);
                    }
                    if ui.button(language.tr("Invite to edit")).clicked() {
                        view.share.pending = Some(Access::Edit);
                    }
                });
                if let Some(link) = view.share.link.clone() {
                    ui.monospace(link.url.as_str());
                    ui.weak(language.tr(link.access.label()));
                    ui.horizontal(|ui| {
                        if ui.button(language.tr("Copy invite link")).clicked() {
                            ui.ctx().copy_text(link.url.clone());
                        }
                        if ui.button(language.tr("End the link")).clicked() {
                            view.share.end_pending = Some(link.id.clone());
                        }
                    });
                } else if view.share.ended {
                    ui.weak(language.tr("The link is ended."));
                }
                if let Some(error) = &view.share.error {
                    ui.label(error);
                }
            } else {
                ui.separator();
                ui.label(language.tr("You can view this live document but not edit it."));
            }
        });
    view.open = open;
}

/// Draw the link-state notice the shell raised for this room: a drop, or the reconnect that ended
/// it. The shell carries it across ticks, so it is still readable after the tick that repaired the
/// link; dismissing it only hides this state, and the status bar keeps saying the link is down.
pub fn notice(view: &mut View, ctx: &egui::Context) {
    let Some(notice) = view.notice.clone() else { return };
    if !view.in_room() {
        return;
    }
    let tokens = theme::Tokens::get(ctx);
    let language = i18n::current(ctx);
    let (bg, border) = match notice.kind {
        NoticeKind::Lost => (tokens.notice_warn_bg, tokens.notice_warn_border),
        NoticeKind::Back => (tokens.notice_info_bg, tokens.notice_info_border),
    };
    let mut dismiss = false;
    egui::Area::new(egui::Id::unique("gridcraft-collab-notice"))
        .anchor(egui::Align2::CENTER_TOP, egui::vec2(0.0, 44.0))
        .order(egui::Order::Foreground)
        .show(ctx, |ui| {
            egui::Frame::NONE.fill(bg).stroke(egui::Stroke::new(1.0, border)).inner_margin(egui::Margin::symmetric(10, 6)).show(ui, |ui| {
                ui.horizontal(|ui| {
                    let label = ui.label(egui::RichText::new(language.tr(&notice.text)).font(theme::ui_font(12.5)).color(tokens.text));
                    ui.ctx().accesskit_node_builder(label.id, |node| node.set_live(egui::accesskit::Live::Polite));
                    if ui.button(language.tr("Dismiss")).clicked() {
                        dismiss = true;
                    }
                });
            });
        });
    if dismiss {
        view.dismiss_notice = true;
        view.notice = None;
    }
}

/// Draw the guest entry for a shared link. A button only asks: the shell dials the relay, redeems
/// the key and joins on its own tick, then reports the room (which clears `join`) or the relay's
/// reason. A link that is expired, revoked or spent therefore looks like a dead link, never like
/// a live room somebody else is typing in.
pub fn join_panel(view: &mut View, ctx: &egui::Context) {
    let Some(join) = view.join.as_mut() else { return };
    let language = i18n::current(ctx);
    let mut open = true;
    let title = if join.ended { language.tr("The room is closed") } else { language.tr("Open a shared link") };
    let mut closed = false;
    egui::Window::new(title)
        .id(egui::Id::unique("gridcraft-collab-join"))
        .anchor(egui::Align2::CENTER_CENTER, egui::vec2(0.0, 0.0))
        .resizable(false)
        .collapsible(false)
        .open(&mut open)
        .show(ctx, |ui| {
            if join.ended {
                // The stay ended mid-room: the relay revoked the grant. The document the room
                // last showed is still the open one, so say so instead of offering a link that
                // will be refused.
                if let Some(reason) = &join.error {
                    ui.label(reason);
                }
                ui.label(language.tr("Your copy of the document stays open; save it to keep your changes."));
                if ui.button(language.tr("Close")).clicked() {
                    closed = true;
                }
                return;
            }
            ui.label(language.tr("Paste a link to join a live document."));
            ui.add(egui::TextEdit::singleline(&mut join.link).desired_width(360.0).hint_text("gridcraft://live/…"));
            ui.horizontal(|ui| {
                let ready = !join.link.trim().is_empty();
                if ui.add_enabled(ready, egui::Button::new(language.tr("Join the room"))).clicked() {
                    join.pending = true;
                    join.error = None;
                }
                if join.pending {
                    ui.weak(language.tr("Joining…"));
                }
            });
            if let Some(error) = &join.error {
                ui.label(error);
            }
        });
    if !open || closed {
        view.join = None;
    }
}

/// Draw the conversation panel for this window's viewport. The panel only reports; the shell
/// performs the read and the post on its own tick, so a slow relay never blocks a frame.
pub fn conversation_panel(view: &mut View, ctx: &egui::Context) {
    let connected = view.connected;
    let access = view.access;
    let language = i18n::current(ctx);
    let Some(conversation) = view.conversation.as_mut() else {
        return;
    };
    if !conversation.open {
        return;
    }
    let mut open = conversation.open;
    egui::Window::new(language.tr("Conversation"))
        .id(egui::Id::unique("gridcraft-collab-conversation"))
        .anchor(egui::Align2::RIGHT_BOTTOM, egui::vec2(-12.0, -12.0))
        .default_size([320.0, 260.0])
        .resizable(true)
        .collapsible(true)
        .open(&mut open)
        .show(ctx, |ui| {
            if !connected {
                ui.label(language.tr("Not connected to the live room."));
                return;
            }
            egui::ScrollArea::vertical().max_height(180.0).stick_to_bottom(true).show(ui, |ui| {
                if conversation.messages.is_empty() {
                    ui.weak(language.tr("No messages yet."));
                }
                for message in &conversation.messages {
                    ui.horizontal_wrapped(|ui| {
                        ui.strong(message.author.as_str());
                        ui.label(message.body.as_str());
                    });
                }
            });
            ui.separator();
            if access == Access::Edit {
                ui.horizontal(|ui| {
                    let entry = ui.add(egui::TextEdit::singleline(&mut conversation.draft).hint_text(language.tr("Write a message")));
                    let entered = entry.lost_focus() && ui.input(|input| input.key_pressed(egui::Key::Enter));
                    if (ui.button(language.tr("Send")).clicked() || entered) && !conversation.draft.trim().is_empty() {
                        conversation.pending = Some(conversation.draft.trim().to_owned());
                    }
                });
            } else {
                ui.weak(language.tr("You can read this live conversation but not post to it."));
            }
            if let Some(error) = &conversation.error {
                ui.label(error);
            }
        });
    conversation.open = open;
}

/// The live link in the status bar: the document and the version it is holding while the room is
/// live, and a warning in the danger colour while the link is down and the shell is reconnecting.
/// A single-user app has no room and draws nothing.
pub fn status(app: &SheetApp, ui: &mut egui::Ui) {
    let Some(view) = app.collab.as_ref().filter(|view| view.in_room()) else { return };
    let tokens = theme::Tokens::get(ui.ctx());
    let language = i18n::current(ui.ctx());
    let (text, color) = if view.connected {
        (format!("{} · v{}", language.tr("Live"), view.version), tokens.text_dim)
    } else {
        (language.tr("Reconnecting…").to_owned(), tokens.danger)
    };
    ui.add_space(12.0);
    ui.add(egui::Label::new(egui::RichText::new(text).font(theme::ui_font(12.5)).color(color)).selectable(false));
}

/// The refusal a view-only client gets for a command that would change the document, if any.
///
/// The gate reads the engine's own registry: a command marked `undoable` is one that changes the
/// document (cells, structure, formatting), and `edit.undo`/`edit.redo` change it through the
/// history. View commands, saves, window switches and UI-only commands pass, so a viewer can
/// still navigate, copy, print and save their own copy.
pub fn refuse_viewer_edit(app: &SheetApp, id: &str) -> Option<String> {
    // A link surface is not a room: until a guest joins, the document is the user's own and stays
    // editable, however the link's access will turn out.
    let view = app.collab.as_ref().filter(|view| view.in_room())?;
    if view.can_edit() {
        return None;
    }
    let changes_document = gridcraft_engine::cmd::find_command(id).is_some_and(|spec| spec.undoable) || matches!(id, "edit.undo" | "edit.redo");
    changes_document.then(|| "You can view this live document but not edit it.".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn app(access: Option<Access>) -> SheetApp {
        let mut session = gridcraft_engine::Session::new();
        session.new_workbook();
        let mut app = SheetApp::new(session, crate::Services::default());
        app.collab = access.map(|access| View {
            document: "room".into(),
            me: "ann".into(),
            access,
            connected: true,
            version: 0,
            participants: Vec::new(),
            open: true,
            share: Share::default(),
            conversation: None,
            join: None,
            stale: false,
            notice: None,
            dismiss_notice: false,
        });
        app
    }

    #[test]
    fn a_room_opens_its_panel_and_keeps_a_closed_one_closed() {
        assert!(panel_starts_open(None), "a window with no view opens the panel with its first room");
        let link = View::join_surface();
        assert!(!link.open);
        assert!(panel_starts_open(Some(&link)), "a guest leaving the link surface starts with the panel open");
        let mut room = app(Some(Access::Edit)).collab.unwrap();
        room.open = false;
        assert!(!panel_starts_open(Some(&room)), "a room the user closed stays closed across ticks");
        room.open = true;
        assert!(panel_starts_open(Some(&room)));
    }

    #[test]
    fn a_viewer_may_read_but_not_change_the_document() {
        let app = app(Some(Access::View));
        assert!(refuse_viewer_edit(&app, "cell.set").is_some());
        assert!(refuse_viewer_edit(&app, "home.insertRows").is_some());
        assert!(refuse_viewer_edit(&app, "edit.undo").is_some(), "undo would change the document");
        assert!(refuse_viewer_edit(&app, "view.zoom").is_none(), "views still change");
        assert!(refuse_viewer_edit(&app, "file.save").is_none(), "a viewer may save a copy");
        assert!(refuse_viewer_edit(&app, "ui.copyPath").is_none());
    }

    #[test]
    fn an_editor_and_a_single_user_are_ungated() {
        let editor = app(Some(Access::Edit));
        assert!(refuse_viewer_edit(&editor, "cell.set").is_none());
        let single_user = app(None);
        assert!(refuse_viewer_edit(&single_user, "cell.set").is_none());
    }

    #[test]
    fn a_formula_bar_commit_queues_a_text_entry() {
        let mut editor = app(Some(Access::Edit));
        editor.begin_edit(Some("hello".into()), true);
        assert!(editor.commit_edit(0, 0, false, false));
        assert_eq!(
            editor.text_entries,
            vec![TextEntry::Cell { sheet: "Sheet1".into(), at: "A1".into(), text: "hello".into() }],
            "a formula-bar cell commit is queued for the room's text surface"
        );

        // Ctrl+Enter over a selection is one range block, so the queue carries the range.
        editor.run("selection.set", serde_json::json!({"range": "A1:B2"})).expect("select the block");
        editor.begin_edit(Some("x\ty\n1\t2".into()), true);
        assert!(editor.commit_edit(0, 0, false, true));
        assert_eq!(
            editor.text_entries.last(),
            Some(&TextEntry::Range { sheet: "Sheet1".into(), range: "A1:B2".into(), text: "x\ty\n1\t2".into() }),
            "a range fill is queued as one text"
        );

        // Typing in the cell itself stays on the ordered feed: no text entry is queued.
        editor.begin_edit(Some("typed".into()), false);
        assert!(editor.commit_edit(0, 0, false, false));
        assert_eq!(editor.text_entries.len(), 2, "an in-cell entry queues no text");

        // A viewer cannot commit at all: the gate refuses it before the local command, so no
        // room write is queued.
        let mut viewer = app(Some(Access::View));
        viewer.begin_edit(Some("nope".into()), true);
        assert!(!viewer.commit_edit(0, 0, false, false), "the room refuses a viewer's entry");
        assert!(viewer.text_entries.is_empty(), "a refused entry queues nothing");
    }

    fn participant(name: &str, at: Option<&str>, sheet: Option<&str>) -> Participant {
        Participant { name: name.into(), access: Access::Edit, at: at.map(str::to_owned), sheet: sheet.map(str::to_owned) }
    }

    #[test]
    fn a_peer_keeps_its_colour_between_clients_and_runs() {
        assert_eq!(peer_color("bob"), peer_color("bob"), "the same name, the same colour");
        assert_ne!(peer_color("bob"), peer_color("ann"), "neighbouring peers differ");
        assert_eq!(participant("bob", None, None).color(), peer_color("bob"));
    }

    #[test]
    fn a_link_lifetime_is_absolute_from_the_mint() {
        assert_eq!(Expiry::Never.at(1_000), None, "a link that never ends asks for no deadline");
        assert_eq!(Expiry::Hour.at(1_000), Some(3_601_000));
        assert_eq!(Expiry::Day.at(1_000), Some(86_401_000));
        assert_eq!(Expiry::Hour.at(u64::MAX), Some(u64::MAX), "a saturated clock never wraps to the past");
        assert_eq!(Expiry::default(), Expiry::Never);
    }

    #[test]
    fn a_place_is_a_cell_or_a_range_and_a_sheet_name_is_not_one() {
        assert_eq!(participant("bob", Some("C4:D6"), Some("Sheet1")).place().map(|place| place.a1()).as_deref(), Some("C4:D6"));
        assert_eq!(participant("bob", Some("B2"), Some("Sheet1")).place().map(|place| place.a1()).as_deref(), Some("B2"));
        assert!(participant("bob", Some("Sheet1"), Some("Sheet1")).place().is_none(), "a sheet name is not a place");
        assert!(participant("bob", None, Some("Sheet1")).place().is_none());
    }
}
