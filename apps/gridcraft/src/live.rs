//! The app-side live room (`collab` feature): feed local edits into a `craft_live::Session`,
//! pump the relay's tail back, and report presence for the participant panel.
//!
//! The room is a sidecar on the app's own tick, not part of the engine's command path:
//!
//! - **feed** diffs the engine workbook against the replica the room holds and submits the
//!   difference as one ordered change set (cells, sheet add/rename/delete/move). A tick with no
//!   difference publishes nothing, and a tick while the link is not `Live` is refused before
//!   anything reaches the relay.
//! - **pump** asks the relay for the tail after the replica's version and applies it. The shell
//!   then adopts the replica's workbook, so every peer converges on the ordered sets.
//! - **presence** is latest-wins per peer and kind, published only when the value changes; the
//!   panel reads the relay's snapshot.
//!
//! The backend is the WebSocket/JWT relay in `gridcraft-collab-server`; the in-process
//! `MockHub` remains only in this module's tests. The envelope is the adapter's `ChangeSet`
//! carried in contract entries, and nothing here invents a protocol.
//!
//! What travels: cell values and formulas, merges, cell formatting (as a style value the peer
//! interns, never as a workbook-local id), cell pictures, Python cells (code and kept result),
//! and sheet structure. A formula-bar entry also goes onto the lock-free `Texts` surface, and the
//! ordered feed skips that address for the tick, so the entry moves no version and takes no lock.
//! A text value that the formula bar would parse as a number is still skipped rather than
//! retyped, and a remote set clears the local undo history because the
//! replica's images are the only structural history the room holds. Catch-up after the relay
//! compacted its journal is a snapshot installed in one step, so no change is lost and no version
//! moves.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::sync::Arc;

use craft_live::{
    Access, ConversationId, Conversations, DocumentId, Entry, Invite, InviteError, InviteId, InviteKey, Invites, Join, JoinRequest, Message,
    OpenOutcome, Presence as PresenceContract, ReplicaId, Role, Sequence, Session as SessionContract, SessionError, SessionId, TextError, TextId,
    TextOp, Texts,
};
use gridcraft_collab_adapter::{
    CellInput, EditError, Op, PresenceKind, PresenceValue, Replica, RoleWrite, SheetKey, SubmitError, TextDraft, cell_text_id, range_text_id,
};
use gridcraft_collab_server::command_tail;
use gridcraft_engine::core::parse::parse_input;
use gridcraft_engine::core::{CellRef, RangeRef, Value};
use gridcraft_engine::model::{Cell, Style, Workbook};
use gridcraft_ui_egui::collab::{Notice, NoticeKind};

/// Where the room's link stands. Only `Live` publishes; a `Connecting` or `Down` tick is refused,
/// and the shell reconnects the session before the next feed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Link {
    Connecting,
    Live,
    Down,
}

/// The link-state notice the window shows: raised on a drop and on the reconnect that ended it,
/// and carried across ticks because the shell often repairs a drop inside the tick that saw it. A
/// notice drawn from that tick alone would blink for one frame.
pub(crate) struct LinkNotice {
    shown: Option<(Notice, u16)>,
    down: bool,
    dismissed: bool,
}

impl LinkNotice {
    /// How many app ticks a raised notice stays. The shell ticks four times a second, so a
    /// reconnect notice is readable for four seconds instead of one frame.
    const TICKS: u16 = 16;

    pub fn new() -> Self {
        Self { shown: None, down: false, dismissed: false }
    }

    /// The link failed: the room is down and edits made meanwhile wait in this window.
    pub fn lost(&mut self) {
        // A drop the user already dismissed is not raised again until the link changes state.
        if self.down && self.dismissed {
            return;
        }
        self.down = true;
        self.dismissed = false;
        self.shown = Some((
            Notice { kind: NoticeKind::Lost, text: "The live link dropped. Your edits stay in this window and sync when it returns.".to_owned() },
            Self::TICKS,
        ));
    }

    /// The link came back; anything typed while it was down was sent on top of the relay's tail.
    pub fn back(&mut self) {
        self.down = false;
        self.dismissed = false;
        self.shown = Some((Notice { kind: NoticeKind::Back, text: "Reconnected. The room is live again.".to_owned() }, Self::TICKS));
    }

    /// The user closed the notice: hide this state until the link changes again.
    pub fn dismiss(&mut self) {
        self.shown = None;
        self.dismissed = true;
    }

    /// One app tick: a raised notice counts down and ends at zero. A drop is refreshed by the next
    /// failed attempt while the room is down, so it stays visible for as long as the outage lasts.
    pub fn advance(&mut self) {
        let Some((_, ticks)) = &mut self.shown else { return };
        *ticks = ticks.saturating_sub(1);
        if *ticks == 0 {
            self.shown = None;
        }
    }

    pub fn current(&self) -> Option<Notice> {
        self.shown.as_ref().map(|(notice, _)| notice.clone())
    }
}

/// Why a room step could not run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum LiveError {
    /// The link is not up: nothing is published in this state.
    NotLive(Link),
    /// This client may watch but not write.
    Viewer,
    /// The relay sequenced past the replica; replay the tail or reload a snapshot.
    Gap { current: u64, got: u64 },
    /// The relay refused a join, a submit or a presence frame.
    Relay(String),
    /// The grant this guest joined under was revoked: the room is closed, not reconnecting. The
    /// relay's own reason travels with it, so the window can say why it lost the room.
    Revoked(String),
}

impl fmt::Display for LiveError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            LiveError::NotLive(link) => write!(f, "the live link is {link:?}; publish is refused"),
            LiveError::Viewer => f.write_str("this client can view the live document but not edit it"),
            LiveError::Gap { current, got } => {
                write!(f, "the relay sequenced at {got} while the room is at {current}; replay the tail")
            }
            LiveError::Relay(message) => f.write_str(message),
            LiveError::Revoked(message) => f.write_str(message),
        }
    }
}

/// One participant, as the relay reports them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Participant {
    pub name: String,
    pub role: Role,
    pub at: Option<String>,
    /// The sheet the peer announced, when it has announced one; a place alone names no sheet.
    pub sheet: Option<String>,
}

/// What one tick did.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Tick {
    /// The room's document changed and the shell should adopt this workbook.
    pub applied: Option<Workbook>,
    /// The tick published a local change set.
    pub published: bool,
}

/// What the room needs from a relay: the contract traits it is written against, plus a tail
/// subscription so a poll does not mint and drop a join every tick. Chat is one more optional
/// contract surface: a room that maps no conversation simply draws no panel.
pub(crate) trait Relay: SessionContract + PresenceContract + Conversations + Texts {
    /// The ordered tail after `after`, served on the already-admitted `session`. A backend with a
    /// subscription (the WebSocket relay) asks for the tail directly; the in-process `MockHub`,
    /// which has none, falls back to a short-lived `Join::After`.
    fn tail_after(&self, document: &DocumentId, session: &SessionId, after: Sequence, role: Role, display: &str) -> Result<Vec<Entry>, SessionError>;

    /// Mint a one-time invite for the room. The transport enforces "only an editor mints"; the
    /// shell only offers the control to an editor, and a refusal surfaces as an error.
    fn mint_invite(&self, document: &DocumentId, access: Access, expires_at_ms: Option<u64>) -> Result<(Invite, InviteKey), InviteError>;

    /// End an invite the room minted, so an unopened link stops admitting. The contract keeps a
    /// grant an invite already handed out; the transport checks the editor role the same way.
    fn revoke_invite(&self, invite: &InviteId) -> Result<(), InviteError>;
}

impl Relay for craft_live::MockHub {
    fn tail_after(
        &self,
        document: &DocumentId,
        _session: &SessionId,
        after: Sequence,
        role: Role,
        display: &str,
    ) -> Result<Vec<Entry>, SessionError> {
        let request = JoinRequest { display: display.to_owned(), role, resume: Join::After(after) };
        let poll = SessionContract::join(self, document, &request)?;
        let tail = poll.tail.clone();
        // A failed leave only leaves an idle session; the tail is already the relay's answer.
        let _ = SessionContract::leave(self, document, &poll.session);
        Ok(tail)
    }

    fn mint_invite(&self, document: &DocumentId, access: Access, expires_at_ms: Option<u64>) -> Result<(Invite, InviteKey), InviteError> {
        Invites::mint(self, document, access, expires_at_ms)
    }

    fn revoke_invite(&self, invite: &InviteId) -> Result<(), InviteError> {
        Invites::revoke(self, invite)
    }
}

impl Relay for gridcraft_collab_server::RemoteSession {
    fn tail_after(
        &self,
        document: &DocumentId,
        session: &SessionId,
        after: Sequence,
        _role: Role,
        _display: &str,
    ) -> Result<Vec<Entry>, SessionError> {
        self.subscribe(document, session, after)
    }

    fn mint_invite(&self, document: &DocumentId, access: Access, expires_at_ms: Option<u64>) -> Result<(Invite, InviteKey), InviteError> {
        Invites::mint(self, document, access, expires_at_ms)
    }

    fn revoke_invite(&self, invite: &InviteId) -> Result<(), InviteError> {
        Invites::revoke(self, invite)
    }
}

/// The live room: one replica in step with a `craft_live::Session`.
pub(crate) struct LiveRoom {
    relay: Arc<dyn Relay>,
    document: DocumentId,
    session: SessionId,
    actor: String,
    role: Role,
    replica: Replica,
    link: Link,
    /// A room document the shell should adopt before feeding (a join that read history).
    pending: Option<Workbook>,
    /// The last presence value published per kind, so a repeated value is not sent again and two
    /// kinds announced in one tick do not displace each other.
    announced: BTreeMap<PresenceKind, PresenceValue>,
    /// The room's conversation, resolved once on the first tick. `None` means the backend has
    /// none, so the app draws no conversation surface.
    conversation: Option<ConversationId>,
    /// Every message the room has read, in id order. `read` is asked from the last id, so a
    /// reconnecting client replays only what it has not seen.
    messages: Vec<Message>,
    /// The replica the relay granted; text operations this room authors carry its identity.
    replica_id: ReplicaId,
    /// The character runs this room has written, by text id. The engine is the merge authority;
    /// the draft only names the ids a later delete tombstones.
    drafts: BTreeMap<TextId, TextDraft>,
    /// Addresses a formula-bar entry just wrote on the text surface. The next ordered feed skips
    /// their content and style: the entry travels lock-free, so replaying it as a set would move
    /// the version and take a lock the contract keeps free.
    text_targets: Vec<TextTarget>,
}

/// One address whose text this room entered through `Texts`; a range covers every cell in it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct TextTarget {
    sheet: SheetKey,
    range: RangeRef,
}

impl LiveRoom {
    /// Join a room. An editor starts the room from `workbook` when the room is fresh and adopts
    /// the room's document when it already has history; a viewer always adopts the room's
    /// document (a fresh room has none until an editor publishes).
    pub fn connect(relay: Arc<dyn Relay>, document: DocumentId, actor: &str, role: Role, workbook: &Workbook) -> Result<LiveRoom, LiveError> {
        Self::join(relay, document, actor, role, Some(workbook))
    }

    /// Join a room from a shared link. The invite key is the credential, so there is no account
    /// behind this client and no local file to offer: the room's document is always the one
    /// shown, and nothing this client holds is fed into the room. The relay resolves the role
    /// from the invite's access, so a view link joins as a viewer whatever the caller asked for.
    pub fn connect_guest(relay: Arc<dyn Relay>, document: DocumentId, actor: &str, role: Role) -> Result<LiveRoom, LiveError> {
        Self::join(relay, document, actor, role, None)
    }

    /// The one join path: `seed` is this client's own workbook, offered to a fresh room; a guest
    /// has none, so the room's copy (even an empty one) is adopted instead.
    fn join(relay: Arc<dyn Relay>, document: DocumentId, actor: &str, role: Role, seed: Option<&Workbook>) -> Result<LiveRoom, LiveError> {
        let request = JoinRequest { display: actor.to_owned(), role, resume: Join::New };
        let joined = SessionContract::join(&*relay, &document, &request).map_err(relay_error)?;
        // The relay resolves the role from the token; the request role was only a hint.
        let role = joined.peer.role;
        let mut replica = Replica::blank(actor, role);
        let pending = match seed {
            Some(workbook) if role.can_write() && joined.tail.is_empty() => {
                let next = replica.next_sheet_key().0;
                let ops = diff(replica.workbook(), replica.sheet_keys(), next, workbook);
                if !ops.is_empty() {
                    replica.submit(&*relay, &document, &joined.session, actor, ops).map_err(submit_error)?;
                }
                None
            }
            _ => {
                if !joined.tail.is_empty() {
                    replica.apply_entries(&command_tail(&joined.tail)).map_err(entries_error)?;
                }
                // A viewer and a guest show the room's copy; neither feeds its own file back.
                Some(replica.workbook().clone())
            }
        };
        Ok(LiveRoom {
            relay,
            document,
            session: joined.session,
            actor: actor.to_owned(),
            role,
            replica,
            link: Link::Live,
            pending,
            announced: BTreeMap::new(),
            conversation: None,
            messages: Vec::new(),
            replica_id: joined.replica,
            drafts: BTreeMap::new(),
            text_targets: Vec::new(),
        })
    }

    pub fn link(&self) -> Link {
        self.link
    }

    pub fn set_link(&mut self, link: Link) {
        self.link = link;
    }

    /// Rejoin the relay's session after a broken link. The ordered tail still comes from
    /// [`LiveRoom::tick`]'s pump, so a reconnect never replays the document itself.
    ///
    /// Edits made while the link was down are not thrown away by the catch-up. The difference
    /// between the engine's document and the replica is taken before the rejoin, the relay's
    /// missed sets are applied first, and those local operations are then re-pointed at the
    /// caught-up sheets and submitted on top: the relay orders them last, so they win their cells
    /// as ordinary last writes instead of being reverted by the peer's state. A sheet a peer
    /// deleted meanwhile is the one structural loss — the delete wins visibility, and an edit to
    /// it is dropped rather than resurrecting the sheet under another name. Returns the merged
    /// workbook to adopt when the catch-up (or the re-anchored local write) changed it.
    pub fn reconnect(&mut self, engine: &Workbook) -> Result<Option<Workbook>, LiveError> {
        if self.link == Link::Live {
            return Ok(None);
        }
        // The sheets as they are before the catch-up: a local op names a key, and after the
        // relay's tail the same sheet may have been renamed, and an added key may have been
        // taken by a peer's own addition.
        let before: Vec<(SheetKey, String)> =
            self.replica.sheet_keys().iter().copied().zip(self.replica.workbook().sheets.iter().map(|sheet| sheet.name.clone())).collect();
        let next = self.replica.next_sheet_key().0;
        let local = diff(self.replica.workbook(), self.replica.sheet_keys(), next, engine);
        self.link = Link::Connecting;
        let request = JoinRequest { display: self.actor.clone(), role: self.role, resume: Join::Session(self.session.clone()) };
        match SessionContract::join(&*self.relay, &self.document, &request) {
            Ok(joined) => {
                self.session = joined.session;
                self.replica_id = joined.replica;
                self.link = Link::Live;
            }
            Err(error) => {
                self.link = Link::Down;
                return Err(relay_error(error));
            }
        }
        // Catch up before writing anything: the local ops are rebased on what peers wrote.
        let caught_up = match self.replay_after(self.replica.version()) {
            Ok(changed) => changed,
            Err(error) => {
                self.link = Link::Down;
                return Err(error);
            }
        };
        let local = rebase_local(local, &before, &self.replica);
        if local.is_empty() || !self.role.can_write() {
            // A viewer's edits are refused by the gate and never reach here; if one does, the
            // caught-up document still replaces the engine so no room write is invented.
            return Ok(caught_up.then(|| self.replica.workbook().clone()));
        }
        let actor = self.actor.clone();
        match self.replica.submit(&*self.relay, &self.document, &self.session, &actor, local) {
            Ok(_) => Ok(caught_up.then(|| self.replica.workbook().clone())),
            Err(error) => {
                // The retained write is still in the engine; the next tick dials and merges again
                // from the replica, which is the only state that may be published.
                self.link = Link::Down;
                Err(submit_error(error))
            }
        }
    }

    pub fn role(&self) -> Role {
        self.role
    }

    pub fn actor(&self) -> &str {
        &self.actor
    }

    /// The room's key for a sheet name, as the replica holds it. The shell resolves a formula-bar
    /// entry's sheet name through this before entering the text.
    pub fn sheet_key(&self, name: &str) -> Option<SheetKey> {
        self.replica.sheet_key(name)
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub fn version(&self) -> u64 {
        self.replica.version()
    }

    pub fn document(&self) -> &DocumentId {
        &self.document
    }

    /// Mint a one-time invite link for this room. Only an editor may share; the transport checks
    /// the session role too, so a shell that shows the control to a viewer cannot mint anyway.
    /// The invite comes back with the key so the shell can end the link it minted.
    pub fn share(&self, access: Access, expires_at_ms: Option<u64>) -> Result<(Invite, InviteKey), LiveError> {
        if self.link != Link::Live {
            return Err(LiveError::NotLive(self.link));
        }
        if !self.role.can_write() {
            return Err(LiveError::Viewer);
        }
        self.relay.mint_invite(&self.document, access, expires_at_ms).map_err(relay_error)
    }

    /// End a link this room minted: an unopened key stops admitting at once. A grant the invite
    /// already handed out outlives it, as the contract says, so this never cuts a guest who has
    /// joined; the transport refuses the same way for a viewer.
    pub fn end_invite(&self, invite: &InviteId) -> Result<(), LiveError> {
        if self.link != Link::Live {
            return Err(LiveError::NotLive(self.link));
        }
        if !self.role.can_write() {
            return Err(LiveError::Viewer);
        }
        self.relay.revoke_invite(invite).map_err(relay_error)
    }

    /// The room's conversation, resolved on the first call. `None` means the backend has no chat,
    /// so the app draws no conversation surface rather than a control that always fails.
    pub fn conversation(&mut self) -> Result<Option<ConversationId>, LiveError> {
        if self.link != Link::Live {
            return Err(LiveError::NotLive(self.link));
        }
        if self.conversation.is_none() {
            self.conversation = Conversations::conversation_for(&*self.relay, &self.document).map_err(relay_error)?;
        }
        Ok(self.conversation.clone())
    }

    pub fn conversation_id(&self) -> Option<&ConversationId> {
        self.conversation.as_ref()
    }

    pub fn messages(&self) -> &[Message] {
        &self.messages
    }

    /// Read the messages after the last id this room holds. A first call with no cursor reads the
    /// whole record; later calls are exactly the replay a reconnect needs.
    pub fn refresh_messages(&mut self) -> Result<usize, LiveError> {
        let Some(conversation) = self.conversation()? else {
            return Ok(0);
        };
        let since = self.messages.last().map(|message| message.id);
        let fresh = Conversations::read(&*self.relay, &conversation, since).map_err(relay_error)?;
        let count = fresh.len();
        self.messages.extend(fresh);
        Ok(count)
    }

    /// Post a message as this client. Only an editor may; the transport enforces the same rule,
    /// so this local check is a shortcut, never the authorization.
    pub fn post_message(&mut self, body: &str) -> Result<(), LiveError> {
        if self.link != Link::Live {
            return Err(LiveError::NotLive(self.link));
        }
        if !self.role.can_write() {
            return Err(LiveError::Viewer);
        }
        let Some(conversation) = self.conversation()? else {
            return Err(LiveError::Relay("this room has no conversation".to_owned()));
        };
        let actor = self.actor.clone();
        let message = Conversations::post(&*self.relay, &conversation, &actor, body).map_err(relay_error)?;
        if self.messages.last().is_none_or(|held| held.id < message.id) {
            self.messages.push(message);
        }
        Ok(())
    }

    /// Read a cell's text/formula through the relay's `Texts` surface. `None` means the room has
    /// no text for that cell yet, not that the cell is empty.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn read_cell_text(&self, sheet: SheetKey, at: CellRef) -> Result<Option<String>, LiveError> {
        if self.link != Link::Live {
            return Err(LiveError::NotLive(self.link));
        }
        match Texts::text(&*self.relay, &self.document, &cell_text_id(sheet, at)) {
            Ok(text) => Ok(Some(text)),
            Err(TextError::Unknown) => Ok(None),
            Err(error) => Err(relay_error(error)),
        }
    }

    /// Read a range's tab-separated block through the relay's `Texts` surface.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn read_range_text(&self, sheet: SheetKey, range: RangeRef) -> Result<Option<String>, LiveError> {
        if self.link != Link::Live {
            return Err(LiveError::NotLive(self.link));
        }
        match Texts::text(&*self.relay, &self.document, &range_text_id(sheet, range)) {
            Ok(text) => Ok(Some(text)),
            Err(TextError::Unknown) => Ok(None),
            Err(error) => Err(relay_error(error)),
        }
    }

    /// Pull a cell's text from the relay and mirror the resolved string into the room's replica.
    /// A poll after a peer's edit is this call; `None` means the room has no text for the cell.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn adopt_cell_text(&mut self, sheet: SheetKey, at: CellRef) -> Result<Option<Workbook>, LiveError> {
        let Some(resolved) = self.read_cell_text(sheet, at)? else {
            return Ok(None);
        };
        self.replica.apply_cell_text(sheet, &at.a1(), &resolved).map_err(relay_error)?;
        Ok(Some(self.replica.workbook().clone()))
    }

    /// Pull a range's text from the relay and mirror the resolved block into the room's replica.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn adopt_range_text(&mut self, sheet: SheetKey, range: RangeRef) -> Result<Option<Workbook>, LiveError> {
        let Some(resolved) = self.read_range_text(sheet, range)? else {
            return Ok(None);
        };
        self.replica.apply_range_text(sheet, &range.a1(), &resolved).map_err(relay_error)?;
        Ok(Some(self.replica.workbook().clone()))
    }

    /// Append characters to a cell's text and mirror the resolved string into the room's replica.
    /// A viewer or commenter is refused before the draft changes; the transport checks the rule too.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn append_cell_text(&mut self, sheet: SheetKey, at: CellRef, text: &str) -> Result<Option<Workbook>, LiveError> {
        self.ensure_writable()?;
        let id = cell_text_id(sheet, at);
        let ops = self.draft(&id).append(text);
        let resolved = self.apply_text(&id, &ops)?;
        self.replica.apply_cell_text(sheet, &at.a1(), &resolved).map_err(relay_error)?;
        Ok(Some(self.replica.workbook().clone()))
    }

    /// Append a tab-separated block to a range's text and mirror the resolved block into the
    /// room's replica cells.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn append_range_text(&mut self, sheet: SheetKey, range: RangeRef, text: &str) -> Result<Option<Workbook>, LiveError> {
        self.ensure_writable()?;
        let id = range_text_id(sheet, range);
        let ops = self.draft(&id).append(text);
        let resolved = self.apply_text(&id, &ops)?;
        self.replica.apply_range_text(sheet, &range.a1(), &resolved).map_err(relay_error)?;
        Ok(Some(self.replica.workbook().clone()))
    }

    /// Enter a cell's formula-bar text as one entry: this editor's previous run in the cell is
    /// replaced, while a peer's concurrent run survives, and the resolved string mirrors into the
    /// room's replica. A viewer or commenter is refused before the draft changes; the text moves no
    /// ordered version and takes no lock, as `Texts` is lock-free by contract.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn set_cell_text(&mut self, sheet: SheetKey, at: CellRef, text: &str) -> Result<Option<Workbook>, LiveError> {
        self.ensure_writable()?;
        let id = cell_text_id(sheet, at);
        let ops = self.draft(&id).replace(text);
        let resolved = self.apply_text(&id, &ops)?;
        self.replica.apply_cell_text(sheet, &at.a1(), &resolved).map_err(relay_error)?;
        self.text_targets.push(TextTarget { sheet, range: RangeRef::cell(at) });
        Ok(Some(self.replica.workbook().clone()))
    }

    /// Enter a range's tab-separated formula-bar block as one entry, replacing this editor's
    /// previous run in the range while a peer's run survives; the resolved block mirrors into the
    /// room's replica cells. A viewer or commenter is refused and the block moves no version.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn set_range_text(&mut self, sheet: SheetKey, range: RangeRef, text: &str) -> Result<Option<Workbook>, LiveError> {
        self.ensure_writable()?;
        let id = range_text_id(sheet, range);
        let ops = self.draft(&id).replace(text);
        let resolved = self.apply_text(&id, &ops)?;
        self.replica.apply_range_text(sheet, &range.a1(), &resolved).map_err(relay_error)?;
        self.text_targets.push(TextTarget { sheet, range });
        Ok(Some(self.replica.workbook().clone()))
    }

    /// The link is up and this client may write. Text entry checks this before it touches a draft,
    /// so a refused viewer leaves its drafts untouched; the transport enforces the same rule.
    #[cfg_attr(not(test), allow(dead_code))]
    fn ensure_writable(&self) -> Result<(), LiveError> {
        if self.link != Link::Live {
            return Err(LiveError::NotLive(self.link));
        }
        if !self.role.can_write() {
            return Err(LiveError::Viewer);
        }
        Ok(())
    }

    #[cfg_attr(not(test), allow(dead_code))]
    fn draft(&mut self, id: &TextId) -> &mut TextDraft {
        let replica = self.replica_id;
        self.drafts.entry(id.clone()).or_insert_with(|| TextDraft::new(id.clone(), replica))
    }

    #[cfg_attr(not(test), allow(dead_code))]
    fn apply_text(&mut self, id: &TextId, ops: &[TextOp]) -> Result<String, LiveError> {
        if self.link != Link::Live {
            return Err(LiveError::NotLive(self.link));
        }
        if !self.role.can_write() {
            return Err(LiveError::Viewer);
        }
        Texts::create(&*self.relay, &self.document, id).map_err(relay_error)?;
        for op in ops {
            Texts::apply(&*self.relay, &self.document, id, op).map_err(relay_error)?;
        }
        Texts::text(&*self.relay, &self.document, id).map_err(relay_error)
    }

    /// Publish the active sheet for this session's presence, when the replica knows its key.
    pub fn announce_sheet(&mut self, name: &str) -> Result<(), LiveError> {
        match self.replica.sheet_key(name) {
            Some(key) => self.announce(PresenceValue::Sheet(key)),
            None => Ok(()),
        }
    }

    /// One room step: pump the relay's tail, then feed the engine's changes.
    ///
    /// Nothing is published unless the link is `Live` and the engine differs from the replica; a
    /// tick that applied a remote tail returns the new workbook and does not feed in the same
    /// step, so a peer's write is never reverted by a stale local copy.
    pub fn tick(&mut self, engine: &Workbook) -> Result<Tick, LiveError> {
        if self.link != Link::Live {
            return Err(LiveError::NotLive(self.link));
        }
        if let Some(applied) = self.pending.take() {
            return Ok(Tick { applied: Some(applied), published: false });
        }
        // Pump: subscribe the admitted session for the tail after the held version. A client below
        // the relay's compaction point receives the split snapshot first, then the retained sets;
        // no join is minted or dropped each tick.
        if self.replay_after(self.replica.version())? {
            return Ok(Tick { applied: Some(self.replica.workbook().clone()), published: false });
        }
        // Feed: only a real difference is published. An address a formula-bar entry just wrote on
        // the text surface is skipped for this tick: the entry travels lock-free, so an ordered
        // set replaying it would move the version and take a lock the contract keeps free.
        let next = self.replica.next_sheet_key().0;
        let mut ops = diff(self.replica.workbook(), self.replica.sheet_keys(), next, engine);
        if !self.text_targets.is_empty() {
            let targets = std::mem::take(&mut self.text_targets);
            ops.retain(|op| !text_target_skipped(op, &targets));
        }
        if ops.is_empty() {
            return Ok(Tick::default());
        }
        if !self.role.can_write() {
            return Err(LiveError::Viewer);
        }
        let actor = self.actor.clone();
        match self.replica.submit(&*self.relay, &self.document, &self.session, &actor, ops) {
            Ok(_) => Ok(Tick { applied: None, published: true }),
            // The relay recorded the set at `got` before the replica saw the peer set that came
            // first. The admitted session can replay that missing tail, so the room closes the
            // gap through the same order it reads every tick instead of tearing the link down.
            Err(SubmitError::Gap { current, got }) => {
                self.replay_after(current)?;
                if self.replica.version() < got {
                    return Err(LiveError::Gap { current: self.replica.version(), got });
                }
                Ok(Tick { applied: Some(self.replica.workbook().clone()), published: false })
            }
            Err(error) => Err(submit_error(error)),
        }
    }

    /// Replay the relay's ordered tail after `after` into the replica. The tail is the only source
    /// of versions, so a gap is closed by applying what the relay already holds, never by moving
    /// the replica's counter. Returns whether any entry was new.
    fn replay_after(&mut self, after: u64) -> Result<bool, LiveError> {
        let tail = self.relay.tail_after(&self.document, &self.session, Sequence(after), self.role, &self.actor).map_err(relay_error)?;
        if tail.is_empty() {
            return Ok(false);
        }
        let applied = self.replica.apply_entries(&command_tail(&tail)).map_err(entries_error)?;
        Ok(applied.iter().any(|step| !step.duplicate))
    }

    /// Publish this session's presence for one kind; a repeated value is not sent again.
    pub fn announce(&mut self, value: PresenceValue) -> Result<(), LiveError> {
        if self.link != Link::Live {
            return Err(LiveError::NotLive(self.link));
        }
        if self.announced.get(&value.kind()) == Some(&value) {
            return Ok(());
        }
        let (kind, payload) = value.to_payload().map_err(|error| LiveError::Relay(error.to_string()))?;
        PresenceContract::publish(&*self.relay, &self.document, &self.session, &kind, payload).map_err(relay_error)?;
        self.announced.insert(value.kind(), value);
        Ok(())
    }

    /// Everyone the relay reports, one row per peer, with the place from their newest presence.
    /// A link that is not live asks the relay nothing, so a down socket cannot stall the panel.
    pub fn participants(&self) -> Vec<Participant> {
        if self.link != Link::Live {
            return Vec::new();
        }
        let Ok(snapshot) = PresenceContract::snapshot(&*self.relay, &self.document) else {
            return Vec::new();
        };
        // One row per peer: the sheet they announced plus the most telling place (cursor over
        // selection over viewport, so a sheet never becomes a place).
        let mut rows: BTreeMap<String, (Participant, u8)> = BTreeMap::new();
        for presence in snapshot {
            let value = PresenceValue::from_payload(&presence.kind, &presence.payload);
            let row = rows
                .entry(presence.peer.display.clone())
                .or_insert_with(|| (Participant { name: presence.peer.display.clone(), role: presence.peer.role, at: None, sheet: None }, 0));
            let Some(value) = value else { continue };
            if let PresenceValue::Sheet(key) = value {
                row.0.sheet = Some(self.sheet_label(key));
                continue;
            }
            let rank = presence_rank(value.kind());
            if rank >= row.1 {
                row.0.at = Some(describe(value, &self.replica));
                row.1 = rank;
            }
        }
        if !rows.contains_key(&self.actor) {
            let mut at = None;
            let mut sheet = None;
            let mut rank = 0;
            for value in self.announced.values() {
                if let PresenceValue::Sheet(key) = value {
                    sheet = Some(self.sheet_label(*key));
                    continue;
                }
                let value_rank = presence_rank(value.kind());
                if value_rank >= rank {
                    at = Some(describe(value.clone(), &self.replica));
                    rank = value_rank;
                }
            }
            rows.insert(self.actor.clone(), (Participant { name: self.actor.clone(), role: self.role, at, sheet }, rank));
        }
        let mut out: Vec<Participant> = rows.into_values().map(|(participant, _)| participant).collect();
        out.sort_by(|left, right| left.name.cmp(&right.name));
        out
    }

    /// A sheet key as this replica names it; a key the replica does not hold keeps its number, so
    /// it matches no sheet name and draws nothing.
    fn sheet_label(&self, key: SheetKey) -> String {
        self.replica.sheet_name(key).map(str::to_owned).unwrap_or_else(|| format!("sheet {}", key.0))
    }
}

/// The room the environment asks for: a document id, this client's name and the role it joins
/// with. `None` leaves the app single-user, with no room and no panel.
pub(crate) fn config_from_env() -> Option<(DocumentId, String, Role)> {
    let document = std::env::var("GRIDCRAFT_LIVE_ROOM").ok()?;
    let document = document.trim();
    if document.is_empty() {
        return None;
    }
    let actor = std::env::var("GRIDCRAFT_LIVE_ACTOR").ok().filter(|actor| !actor.trim().is_empty()).unwrap_or_else(|| "Me".to_owned());
    let role = match std::env::var("GRIDCRAFT_LIVE_ROLE").as_deref() {
        Ok("view") | Ok("View") => Role::View,
        Ok("comment") | Ok("Comment") => Role::Comment,
        _ => Role::Edit,
    };
    Some((DocumentId::new(document.to_owned()), actor, role))
}

/// The relay this client dials: a WebSocket URL and the cabinet-issued token. Both are required;
/// without them the app stays single-user rather than opening an in-process room.
pub(crate) fn transport_from_env() -> Option<(String, String)> {
    let url = std::env::var("GRIDCRAFT_LIVE_URL").ok()?;
    let url = url.trim();
    let token = std::env::var("GRIDCRAFT_LIVE_TOKEN").ok()?;
    let token = token.trim();
    (!url.is_empty() && !token.is_empty()).then(|| (url.to_owned(), token.to_owned()))
}

/// A user-facing share string: the relay to dial, the room, and the one-time key. It is opaque to
/// the host; a guest client reads the relay and calls `RemoteSession::connect_guest` with the key.
pub(crate) fn share_link(relay_url: &str, document: &DocumentId, key: &InviteKey) -> String {
    format!("gridcraft://live/{}?relay={relay_url}&invite={}", document.as_str(), key.as_str())
}

/// A shared link taken apart: the room it names, the relay to dial and the one-time key. The key
/// is the whole credential, so nothing else in the link is trusted to name a document.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ShareAddress {
    pub document: DocumentId,
    pub relay: String,
    pub key: InviteKey,
}

/// Why a string is not a live share link.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LinkError {
    /// Not `gridcraft://live/…`, so it names no live room (a `gridcraft://workbook` URI is not one).
    NotLive,
    /// The link has no room segment.
    NoRoom,
    /// The link names no relay to dial.
    NoRelay,
    /// The link carries no invite key.
    NoKey,
}

impl fmt::Display for LinkError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            LinkError::NotLive => f.write_str("this is not a GridCraft live link"),
            LinkError::NoRoom => f.write_str("the link names no room"),
            LinkError::NoRelay => f.write_str("the link names no relay"),
            LinkError::NoKey => f.write_str("the link carries no invite key"),
        }
    }
}

/// Why a share link did not become a room: the address itself, or the relay's refusal (an expired,
/// revoked or spent key, or a relay this client cannot reach).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum GuestError {
    Link(LinkError),
    /// The relay's own reason, passed through: "the invite has expired", "the invite was revoked".
    Refused(String),
}

impl fmt::Display for GuestError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            GuestError::Link(error) => error.fmt(f),
            GuestError::Refused(reason) => f.write_str(reason),
        }
    }
}

impl From<LinkError> for GuestError {
    fn from(error: LinkError) -> Self {
        GuestError::Link(error)
    }
}

/// Read a `gridcraft://live/<room>?relay=<url>&invite=<key>` link. The two parameters may come in
/// either order; an unknown parameter is ignored so a host may add its own without breaking the
/// client, but a link missing the room, the relay or the key is refused rather than guessed at.
pub(crate) fn parse_share_link(text: &str) -> Result<ShareAddress, LinkError> {
    let rest = text.trim().strip_prefix("gridcraft://live/").ok_or(LinkError::NotLive)?;
    let (room, query) = rest.split_once('?').unwrap_or((rest, ""));
    let room = room.trim_end_matches('/');
    if room.is_empty() {
        return Err(LinkError::NoRoom);
    }
    let mut relay = None;
    let mut key = None;
    for pair in query.split('&').filter(|pair| !pair.is_empty()) {
        let (name, value) = pair.split_once('=').unwrap_or((pair, ""));
        match name {
            "relay" => relay = Some(value.to_owned()),
            "invite" => key = Some(value.to_owned()),
            _ => {}
        }
    }
    let relay = relay.filter(|relay| !relay.is_empty()).ok_or(LinkError::NoRelay)?;
    let key = key.filter(|key| !key.is_empty()).ok_or(LinkError::NoKey)?;
    Ok(ShareAddress { document: DocumentId::new(room), relay, key: InviteKey::new(key) })
}

/// A shared link the app was opened with. The cabinet hands `gridcraft://live/…` to the app, so
/// the link is the whole configuration: no account token and no relay URL are set separately.
pub(crate) fn share_link_from_env() -> Option<String> {
    let link = std::env::var("GRIDCRAFT_LIVE_LINK").ok()?;
    let link = link.trim();
    (!link.is_empty()).then(|| link.to_owned())
}

/// The name a guest joins under. A guest has no account, so the default is a neutral label rather
/// than the account path's "Me"; `GRIDCRAFT_LIVE_ACTOR` still names the person when the host
/// knows it.
pub(crate) fn guest_actor_from_env() -> String {
    std::env::var("GRIDCRAFT_LIVE_ACTOR").ok().filter(|actor| !actor.trim().is_empty()).unwrap_or_else(|| "Guest".to_owned())
}

/// Turn a share link into a room, without an account: dial the relay with the key alone, redeem it
/// (the preview fixed the room, the redemption is what admits a join) and join with the access the
/// grant carries. An expired, revoked, spent or unknown key fails here with the relay's own reason,
/// before anything of this client's own file is published.
pub(crate) fn join_share_link(text: &str, actor: &str) -> Result<LiveRoom, GuestError> {
    let address = parse_share_link(text)?;
    let (session, preview) = gridcraft_collab_server::RemoteSession::connect_guest(&address.relay, address.key.as_str()).map_err(dial_error)?;
    let access = match Invites::open(&session, &address.key, actor) {
        Ok(OpenOutcome::Granted(grant) | OpenOutcome::Replayed(grant)) => grant.access,
        Err(error) => return Err(GuestError::Refused(error.to_string())),
    };
    let relay: Arc<dyn Relay> = Arc::new(session);
    let role = match access {
        Access::Edit => Role::Edit,
        Access::Comment => Role::Comment,
        Access::View => Role::View,
    };
    LiveRoom::connect_guest(relay, preview.document, actor, role).map_err(|error| GuestError::Refused(error.to_string()))
}

/// The rejoin a join surface asks the shell for: the room and the relay URL the link named, so a
/// guest editor's later mint uses that same relay. The refusal is the parser's or the relay's own
/// reason (expired, revoked, spent, unknown key), and it is returned before any local document is
/// published, so a link opened from the menu behaves exactly like one the window started with.
pub(crate) fn join_asked(text: &str, actor: &str) -> Result<(LiveRoom, String), GuestError> {
    let address = parse_share_link(text)?;
    let room = join_share_link(text, actor)?;
    Ok((room, address.relay))
}

/// A dial that never reached a preview: an unknown key is refused at the handshake, which the
/// transport reports as a refused token — the link is what to tell the user about, not the token.
fn dial_error(error: gridcraft_collab_server::ClientError) -> GuestError {
    match error {
        gridcraft_collab_server::ClientError::Auth => GuestError::Refused("the relay does not know this link's key".to_owned()),
        other => GuestError::Refused(other.to_string()),
    }
}

/// Which presence kind names a place best when a peer holds several.
fn presence_rank(kind: PresenceKind) -> u8 {
    match kind {
        PresenceKind::Cursor => 3,
        PresenceKind::Selection => 2,
        PresenceKind::ActiveSheet => 1,
        PresenceKind::Viewport => 0,
    }
}

fn describe(value: PresenceValue, replica: &Replica) -> String {
    match value {
        PresenceValue::Sheet(key) => replica.sheet_name(key).map(str::to_owned).unwrap_or_else(|| format!("sheet {}", key.0)),
        PresenceValue::Cursor(at) => at.a1(),
        PresenceValue::Selection(range) => range.a1(),
        PresenceValue::Viewport { top, .. } => top.a1(),
    }
}

fn relay_error(error: impl fmt::Display) -> LiveError {
    let message = error.to_string();
    // A revoked grant is not a broken link: reconnecting would only be refused again, so the
    // shell closes the room and keeps the document instead of retrying forever. The transport
    // wraps every protocol refusal as an invalid request, so the grant's name may sit inside it.
    if message.starts_with("revoked") || message.contains(": revoked") {
        return LiveError::Revoked(message);
    }
    LiveError::Relay(message)
}

fn submit_error(error: SubmitError) -> LiveError {
    match error {
        SubmitError::Gap { current, got } => LiveError::Gap { current, got },
        SubmitError::Edit(EditError::Viewer) => LiveError::Viewer,
        other => relay_error(other),
    }
}

fn entries_error(error: gridcraft_collab_adapter::EntryError) -> LiveError {
    relay_error(error)
}

/// Whether an ordered op replays content that a formula-bar entry already wrote on the text
/// surface. Only the entry's own address is skipped, and only for the tick that follows it.
fn text_target_skipped(op: &Op, targets: &[TextTarget]) -> bool {
    let (sheet, at) = match op {
        Op::Cell { sheet, at, .. } | Op::SetStyle { sheet, at, .. } | Op::SetPython { sheet, at, .. } => (*sheet, *at),
        _ => return false,
    };
    targets.iter().any(|target| target.sheet == sheet && target.range.contains(at))
}

/// The ordered change set that turns `from` into `to` under the replica's sheet keys.
///
/// Sheet operations come first (the cell operations address the keys after a rename, add, delete
/// or move), then merges, then cells: a content write, a Python code change, a style change and a
/// picture change per address. A cell the wire cannot carry faithfully is skipped rather than
/// retyped: error/array caches and a text value that the formula bar would parse as a number.
fn diff(from: &Workbook, from_keys: &[SheetKey], mut next_key: u64, to: &Workbook) -> Vec<Op> {
    let mut ops = Vec::new();
    let mut mapping: Vec<(String, SheetKey)> = from.sheets.iter().zip(from_keys).map(|(sheet, key)| (sheet.name.clone(), *key)).collect();
    let now_names: Vec<&str> = to.sheets.iter().map(|sheet| sheet.name.as_str()).collect();

    // A rename keeps the sheet's key, so its cells and history stay attached; only a workbook
    // with the same sheet count can tell a rename from an add plus a delete.
    if from.sheets.len() == to.sheets.len() {
        for index in 0..to.sheets.len() {
            let now_name = &to.sheets[index].name;
            let Some((name, key)) = mapping.get(index).map(|(name, key)| (name.clone(), *key)) else {
                continue;
            };
            // A name that still exists elsewhere in either workbook is a move, not a rename; a
            // real rename has left the old name and taken a name nothing else holds.
            if name == *now_name || now_names.contains(&name.as_str()) || mapping.iter().any(|(known, _)| known == now_name) {
                continue;
            }
            ops.push(Op::RenameSheet { sheet: key, name: now_name.clone() });
            if let Some((name, _)) = mapping.get_mut(index) {
                *name = now_name.clone();
            }
        }
    }

    // Deleted sheets leave their keys behind; added ones get the next free key.
    let mut kept: Vec<(String, SheetKey)> = Vec::with_capacity(mapping.len());
    for (name, key) in mapping {
        if now_names.contains(&name.as_str()) {
            kept.push((name, key));
        } else {
            ops.push(Op::DeleteSheet { sheet: key });
        }
    }
    let mut mapping = kept;
    for name in &now_names {
        if !mapping.iter().any(|(known, _)| known == name) {
            let key = SheetKey(next_key);
            next_key = next_key.saturating_add(1);
            ops.push(Op::AddSheet { key, name: (*name).to_owned() });
            mapping.push(((*name).to_owned(), key));
        }
    }
    // Sheet order follows the target, one move at a time.
    for (index, name) in now_names.iter().enumerate() {
        if mapping.get(index).is_some_and(|(known, _)| known == name) {
            continue;
        }
        if let Some(position) = mapping.iter().position(|(known, _)| known == name) {
            let entry = mapping.remove(position);
            ops.push(Op::MoveSheet { sheet: entry.1, to: index as u32 });
            mapping.insert(index, entry);
        }
    }

    // Per sheet, matched by name: a renamed sheet still compares against its own content.
    let system = to.date_system;
    for sheet in &to.sheets {
        let Some(key) = mapping.iter().find(|(name, _)| name == &sheet.name).map(|(_, key)| *key) else {
            continue;
        };
        let base = from.sheets.iter().find(|known| known.name == sheet.name);

        // Merges first: a merge clears the cells it covers, so the content ops that follow see
        // the sheet as it ends up.
        let before_merges = base.map(|base| base.merges.clone()).unwrap_or_default();
        for range in &before_merges {
            if !sheet.merges.contains(range) {
                ops.push(Op::Unmerge { sheet: key, range: *range });
            }
        }
        for range in &sheet.merges {
            if !before_merges.contains(range) {
                ops.push(Op::Merge { sheet: key, range: *range });
            }
        }

        let mut at: BTreeSet<CellRef> = sheet.cells.iter().map(|(at, _)| at).collect();
        if let Some(base) = base {
            at.extend(base.cells.iter().map(|(at, _)| at));
        }
        for cell_at in at {
            let before = base.and_then(|base| base.cells.get(cell_at));
            let after = sheet.cells.get(cell_at);

            // Python is carried by its code (and kept result), not by input text: compare it
            // separately and let the content op handle a transition to or from a Python cell.
            let before_py = before.and_then(|cell| cell.py.as_deref());
            let after_py = after.and_then(|cell| cell.py.as_deref());
            if before_py != after_py {
                ops.push(Op::SetPython { sheet: key, at: cell_at, py: after_py.cloned() });
            }
            match (before_py, after_py) {
                (None, None) => {
                    if !same_content(before, after) {
                        push_content(&mut ops, key, cell_at, after, system);
                    }
                }
                // Both Python cells: the code op above carries the change.
                (Some(_), Some(_)) => {}
                // A transition needs the non-Python side's content as well.
                _ => push_content(&mut ops, key, cell_at, after, system),
            }

            // Formatting travels as a style value, interned by the receiver; only a resolved
            // difference is sent, so two style tables that number the same format differently
            // do not produce a change.
            let before_style = before.map(|cell| cell.style);
            let after_style = after.map(|cell| cell.style);
            let changed = match (before_style, after_style) {
                (Some(before), Some(after)) => from.styles.get(before) != to.styles.get(after),
                (Some(before), None) => *from.styles.get(before) != Style::default(),
                (None, Some(after)) => *to.styles.get(after) != Style::default(),
                (None, None) => false,
            };
            if changed {
                let style = after_style.map(|id| to.styles.get(id).clone()).filter(|style| style != &Style::default());
                ops.push(Op::SetStyle { sheet: key, at: cell_at, style });
            }
        }

        // Pictures last: a cell write removes the picture at an address, so the picture op
        // re-adds one the target still holds.
        let mut pictures: BTreeSet<CellRef> = sheet.cell_pictures.keys().copied().collect();
        if let Some(base) = base {
            pictures.extend(base.cell_pictures.keys().copied());
        }
        for at in pictures {
            let before = base.and_then(|base| base.cell_pictures.get(&at));
            let after = sheet.cell_pictures.get(&at);
            if before != after {
                ops.push(Op::SetPicture { sheet: key, at, picture: after.cloned() });
            }
        }
    }
    ops
}

/// Re-point a local diff at the sheets the caught-up replica still holds.
///
/// The diff was taken against the replica as it stood when the link dropped, so its keys name
/// sheets that may have moved since: a rename keeps the key, an addition may have taken a key a
/// peer then also assigned, and a deletion leaves nothing to write to. The helper maps the same
/// operations onto the caught-up keys: an addition whose name now exists lands on that sheet, a
/// colliding new key takes the next free one, and an edit on a sheet a peer deleted is dropped
/// (the structural change wins visibility; it is not resurrected under a different name).
fn rebase_local(ops: Vec<Op>, before: &[(SheetKey, String)], replica: &Replica) -> Vec<Op> {
    let current: BTreeMap<SheetKey, String> =
        replica.sheet_keys().iter().copied().zip(replica.workbook().sheets.iter().map(|sheet| sheet.name.clone())).collect();
    let old_names: BTreeMap<SheetKey, String> = before.iter().cloned().collect();
    let mut names: BTreeMap<String, SheetKey> = current.iter().map(|(key, name)| (name.clone(), *key)).collect();
    let mut mapped: BTreeMap<SheetKey, SheetKey> = current.keys().map(|key| (*key, *key)).collect();
    let mut next = replica.next_sheet_key().0;
    let target = |key: SheetKey, mapped: &BTreeMap<SheetKey, SheetKey>, names: &BTreeMap<String, SheetKey>| {
        mapped.get(&key).copied().or_else(|| old_names.get(&key).and_then(|name| names.get(name)).copied())
    };
    let mut out = Vec::with_capacity(ops.len());
    for op in ops {
        macro_rules! with_sheet {
            ($sheet:expr, |$key:ident| $build:expr) => {
                match target($sheet, &mapped, &names) {
                    Some($key) => out.push($build),
                    None => {}
                }
            };
        }
        match op {
            Op::AddSheet { key: old, name } => {
                if let Some(existing) = names.get(&name) {
                    // A peer added the same sheet: the local cells below go onto that one.
                    mapped.insert(old, *existing);
                    continue;
                }
                // A peer's own addition may already hold the key this diff had picked.
                let key = if current.contains_key(&old) || mapped.values().any(|taken| *taken == old) {
                    let fresh = SheetKey(next);
                    next = next.saturating_add(1);
                    fresh
                } else {
                    old
                };
                mapped.insert(old, key);
                names.insert(name.clone(), key);
                out.push(Op::AddSheet { key, name });
            }
            Op::Cell { sheet, at, input } => with_sheet!(sheet, |sheet| Op::Cell { sheet, at, input }),
            Op::Merge { sheet, range } => with_sheet!(sheet, |sheet| Op::Merge { sheet, range }),
            Op::Unmerge { sheet, range } => with_sheet!(sheet, |sheet| Op::Unmerge { sheet, range }),
            Op::SetStyle { sheet, at, style } => with_sheet!(sheet, |sheet| Op::SetStyle { sheet, at, style }),
            Op::SetPicture { sheet, at, picture } => with_sheet!(sheet, |sheet| Op::SetPicture { sheet, at, picture }),
            Op::SetPython { sheet, at, py } => with_sheet!(sheet, |sheet| Op::SetPython { sheet, at, py }),
            Op::RenameSheet { sheet, name } => with_sheet!(sheet, |sheet| Op::RenameSheet { sheet, name }),
            Op::InsertLines { sheet, axis, at, count } => with_sheet!(sheet, |sheet| Op::InsertLines { sheet, axis, at, count }),
            Op::DeleteLines { sheet, axis, at, count } => with_sheet!(sheet, |sheet| Op::DeleteLines { sheet, axis, at, count }),
            Op::DeleteSheet { sheet } => with_sheet!(sheet, |sheet| Op::DeleteSheet { sheet }),
            Op::MoveSheet { sheet, to } => with_sheet!(sheet, |sheet| Op::MoveSheet { sheet, to }),
            Op::RestoreCell { sheet, at, cell, picture } => with_sheet!(sheet, |sheet| Op::RestoreCell { sheet, at, cell, picture }),
            op @ Op::RestoreStructure { .. } => out.push(op),
        }
    }
    out
}

/// One cell's content op, or none when the wire cannot carry it faithfully.
fn push_content(ops: &mut Vec<Op>, sheet: SheetKey, at: CellRef, after: Option<&Cell>, system: gridcraft_engine::core::DateSystem) {
    match after {
        Some(cell) => {
            if let Some(input) = wire_input(cell, system) {
                ops.push(Op::Cell { sheet, at, input });
            }
        }
        None => ops.push(Op::Cell { sheet, at, input: CellInput::Blank }),
    }
}

/// Whether two cells carry the same wire content. Python cells are not compared: they do not
/// travel in this increment.
fn same_content(before: Option<&Cell>, after: Option<&Cell>) -> bool {
    match (before, after) {
        (Some(before), Some(after)) if before.py.is_some() || after.py.is_some() => true,
        (Some(before), Some(after)) => before.input_text() == after.input_text(),
        (None, None) => true,
        (Some(before), None) => before.py.is_none() && before.input_text().is_empty(),
        (None, Some(after)) => after.py.is_some() || after.input_text().is_empty(),
    }
}

/// The wire input for a cell, or `None` when the formula bar would not read it back as the same
/// value (a typed number is exact; text that parses as a number is skipped).
fn wire_input(cell: &Cell, system: gridcraft_engine::core::DateSystem) -> Option<CellInput> {
    if cell.py.is_some() {
        return None;
    }
    if cell.formula.is_some() {
        return Some(CellInput::Auto(cell.input_text()));
    }
    match &cell.value {
        // Shortest round-tripping form, so the peer's parse lands on the same `f64`.
        Value::Number(number) => Some(CellInput::Auto(format!("{number}"))),
        Value::Bool(flag) => Some(CellInput::Auto(if *flag { "TRUE" } else { "FALSE" }.to_owned())),
        Value::Text(text) => {
            let parsed = parse_input(text, system);
            (parsed.value.as_text() == Some(text.as_ref())).then(|| CellInput::Auto(cell.input_text()))
        }
        Value::Empty => Some(CellInput::Blank),
        Value::Error(_) | Value::Array(_) => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gridcraft_engine::core::RangeRef;
    use gridcraft_engine::model::Sheet;

    fn cell(_at: &str, input: &str) -> Cell {
        Cell::value(gridcraft_engine::core::parse::parse_input(input, gridcraft_engine::core::DateSystem::D1900).value)
    }

    fn workbook(rows: &[(&str, &str)]) -> Workbook {
        let mut workbook = Workbook::new();
        let sheet = Arc::make_mut(&mut workbook.sheets[0]);
        for (at, input) in rows {
            sheet.set_cell(CellRef::parse(at).expect("cell address"), cell(at, input));
        }
        workbook
    }

    #[test]
    fn a_reconnect_notice_outlives_the_tick_that_saw_the_drop() {
        let mut notice = LinkNotice::new();
        assert!(notice.current().is_none(), "a live room raises no notice");
        notice.lost();
        assert_eq!(notice.current().map(|notice| notice.kind), Some(NoticeKind::Lost));
        notice.advance();
        assert!(notice.current().is_some(), "the drop notice is still there after a tick");
        notice.back();
        assert_eq!(notice.current().map(|notice| notice.kind), Some(NoticeKind::Back));
        for _ in 0..LinkNotice::TICKS {
            notice.advance();
        }
        assert!(notice.current().is_none(), "a recovery notice ends on its own");
    }

    #[test]
    fn a_dismissed_notice_waits_for_the_next_link_change() {
        let mut notice = LinkNotice::new();
        notice.lost();
        notice.dismiss();
        notice.lost();
        assert!(notice.current().is_none(), "a dismissed drop is not raised again while the link stays down");
        notice.back();
        assert!(notice.current().is_some(), "a recovery is a new state and is announced");
    }

    fn value(workbook: &Workbook, at: &str) -> Option<Value> {
        let at = CellRef::parse(at).expect("cell address");
        workbook.sheets.first().and_then(|sheet| sheet.cells.get(at)).map(|cell| cell.value.clone())
    }

    fn room(hub: &Arc<craft_live::MockHub>, actor: &str, role: Role, wb: &Workbook) -> LiveRoom {
        LiveRoom::connect(hub.clone(), DocumentId::new("room"), actor, role, wb).expect("joined the room")
    }

    #[test]
    fn two_clients_converge_over_the_mock_hub() {
        let hub = Arc::new(craft_live::MockHub::new());
        let mut ann = room(&hub, "ann", Role::Edit, &workbook(&[("A1", "1")]));
        let mut bob = room(&hub, "bob", Role::Edit, &Workbook::new());

        // Bob joined a room that already has history: he adopts its document first.
        let adopted = bob.tick(&Workbook::new()).expect("pump").applied.expect("the room's document");
        assert_eq!(value(&adopted, "A1"), Some(Value::Number(1.0)));

        // Ann edits; Bob's next tick pumps the ordered set.
        let changed = workbook(&[("A1", "1"), ("B1", "=A1*2")]);
        assert!(ann.tick(&changed).expect("feed").published);
        let from_ann = bob.tick(&adopted).expect("pump").applied.expect("ann's set");
        assert_eq!(value(&from_ann, "B1"), Some(Value::Number(2.0)));

        // Bob edits and ann receives it.
        let mut bob_doc = from_ann;
        Arc::make_mut(&mut bob_doc.sheets[0]).set_cell(CellRef::parse("C1").expect("cell address"), cell("C1", "hello"));
        assert!(bob.tick(&bob_doc).expect("feed").published);
        let from_bob = ann.tick(&changed).expect("pump").applied.expect("bob's set");
        assert_eq!(value(&from_bob, "C1"), Some(Value::text("hello")));
        assert_eq!(bob.version(), 3);
        assert_eq!(ann.version(), 3);
    }

    #[test]
    fn a_gap_is_closed_by_replaying_the_admitted_tail() {
        let hub = Arc::new(craft_live::MockHub::new());
        let mut ann = room(&hub, "ann", Role::Edit, &workbook(&[("A1", "1")]));
        // Bob joins after ann's first set, so his replica is at version 1.
        let mut bob = room(&hub, "bob", Role::Edit, &Workbook::new());
        assert_eq!(bob.version(), 1);

        // Ann writes twice while Bob is not pumping.
        assert!(ann.tick(&workbook(&[("A1", "1"), ("B1", "2")])).expect("feed").published);
        assert!(ann.tick(&workbook(&[("A1", "1"), ("B1", "2"), ("C1", "3")])).expect("feed").published);
        assert_eq!(ann.version(), 3);

        // Bob authors before replaying: the relay sequences at 4 and the submit reports the gap.
        let target = workbook(&[("A1", "1"), ("D1", "4")]);
        let ops = diff(bob.replica.workbook(), bob.replica.sheet_keys(), bob.replica.next_sheet_key().0, &target);
        let gap = bob
            .replica
            .submit(&*bob.relay, &bob.document, &bob.session, "bob", ops)
            .expect_err("a lagging writer cannot name the relay's next position");
        assert_eq!(gap, SubmitError::Gap { current: 1, got: 4 });

        // The same admitted session replays the missing tail, including bob's accepted set.
        assert!(bob.replay_after(1).expect("the tail replays"));
        assert_eq!(bob.version(), 4, "the relay head is the version");
        for (at, number) in [("B1", 2.0), ("C1", 3.0), ("D1", 4.0)] {
            assert_eq!(value(bob.replica.workbook(), at), Some(Value::Number(number)), "{at} reached bob");
        }
        // A second replay is a duplicate and never moves the version.
        assert!(!bob.replay_after(1).expect("a replay is safe"));
        assert_eq!(bob.version(), 4);
    }

    #[test]
    fn an_unchanged_workbook_publishes_nothing() {
        let hub = Arc::new(craft_live::MockHub::new());
        let mut ann = room(&hub, "ann", Role::Edit, &workbook(&[("A1", "7")]));
        assert_eq!(ann.version(), 1, "the join state is the first ordered set");
        let quiet = workbook(&[("A1", "7")]);
        let tick = ann.tick(&quiet).expect("a quiet tick");
        assert!(!tick.published);
        assert_eq!(ann.version(), 1);
        assert!(ann.tick(&quiet).expect("still quiet").applied.is_none());
    }

    #[test]
    fn a_viewer_is_refused_and_publishes_nothing() {
        let hub = Arc::new(craft_live::MockHub::new());
        let mut ann = room(&hub, "ann", Role::Edit, &workbook(&[("A1", "1")]));
        let mut viewer = room(&hub, "vic", Role::View, &Workbook::new());
        let adopted = viewer.tick(&Workbook::new()).expect("pump").applied.expect("the room's document");

        ann.tick(&workbook(&[("A1", "2")])).expect("ann's edit");
        let seen = viewer.tick(&adopted).expect("pump").applied.expect("ann's set");
        assert_eq!(value(&seen, "A1"), Some(Value::Number(2.0)));
        assert_eq!(viewer.version(), 2);

        let edited = workbook(&[("A1", "3")]);
        assert_eq!(viewer.tick(&edited), Err(LiveError::Viewer));
        assert_eq!(viewer.version(), 2, "nothing was applied or published");
    }

    #[test]
    fn a_tick_is_refused_while_the_link_is_down() {
        let hub = Arc::new(craft_live::MockHub::new());
        let mut ann = room(&hub, "ann", Role::Edit, &workbook(&[("A1", "1")]));
        let edited = workbook(&[("A1", "9")]);
        ann.set_link(Link::Connecting);
        assert_eq!(ann.tick(&edited), Err(LiveError::NotLive(Link::Connecting)));
        ann.set_link(Link::Down);
        assert_eq!(ann.tick(&edited), Err(LiveError::NotLive(Link::Down)));
        assert_eq!(ann.version(), 1);
        assert_eq!(ann.reconnect(&edited).expect("the session is rejoined"), None, "only the local side moved");
        assert_eq!(ann.link(), Link::Live);
        assert_eq!(ann.version(), 2, "the offline edit was published on the rejoin");
        assert_eq!(ann.tick(&edited).expect("a caught-up tick"), Tick::default());
    }

    #[test]
    fn a_reconnect_merges_both_sides_and_keeps_the_offline_edit() {
        let hub = Arc::new(craft_live::MockHub::new());
        let mut ann = room(&hub, "ann", Role::Edit, &workbook(&[("A1", "1")]));
        let mut bob = room(&hub, "bob", Role::Edit, &Workbook::new());
        let adopted = bob.tick(&Workbook::new()).expect("pump").applied.expect("the room's document");
        assert_eq!(value(&adopted, "A1"), Some(Value::Number(1.0)));

        // Bob's link drops. Ann writes A2 while he is cut off; Bob writes B1 without the room.
        bob.set_link(Link::Down);
        let ann_doc = workbook(&[("A1", "1"), ("A2", "ann")]);
        assert!(ann.tick(&ann_doc).expect("ann feeds").published);
        let mut bob_doc = adopted;
        Arc::make_mut(&mut bob_doc.sheets[0]).set_cell(CellRef::parse("B1").expect("cell address"), cell("B1", "bob"));
        assert_eq!(bob.tick(&bob_doc), Err(LiveError::NotLive(Link::Down)), "a down link publishes nothing");

        // The rejoin catches up first, then writes the offline edit on top of the new state.
        let merged = bob.reconnect(&bob_doc).expect("reconnect").expect("a merged document to adopt");
        assert_eq!(value(&merged, "A2"), Some(Value::text("ann")), "the peer's write arrives");
        assert_eq!(value(&merged, "B1"), Some(Value::text("bob")), "the offline edit survives");
        assert_eq!(value(&merged, "A1"), Some(Value::Number(1.0)));
        assert_eq!(bob.tick(&merged).expect("a caught-up tick"), Tick::default(), "nothing left to apply or publish");
        let ann_sees = ann.tick(&ann_doc).expect("pump").applied.expect("bob's re-anchored set");
        assert_eq!(value(&ann_sees, "B1"), Some(Value::text("bob")), "the room receives the offline edit");
        assert_eq!(bob.version(), 3);
        assert_eq!(ann.version(), 3);
    }

    #[test]
    fn a_reconnect_without_local_edits_just_catches_up() {
        let hub = Arc::new(craft_live::MockHub::new());
        let mut ann = room(&hub, "ann", Role::Edit, &workbook(&[("A1", "1")]));
        let mut bob = room(&hub, "bob", Role::Edit, &Workbook::new());
        let adopted = bob.tick(&Workbook::new()).expect("pump").applied.expect("the room's document");

        bob.set_link(Link::Down);
        let ann_doc = workbook(&[("A1", "1"), ("A2", "ann")]);
        assert!(ann.tick(&ann_doc).expect("ann feeds").published);

        let merged = bob.reconnect(&adopted).expect("reconnect").expect("the caught-up document");
        assert_eq!(value(&merged, "A2"), Some(Value::text("ann")));
        assert_eq!(bob.tick(&merged).expect("a caught-up tick"), Tick::default());
    }

    #[test]
    fn a_revoked_refusal_is_a_closed_room_not_a_broken_link() {
        let revoked = "invalid request: revoked: the invite's grant was revoked";
        assert_eq!(relay_error(revoked), LiveError::Revoked(revoked.to_owned()), "a revoked grant ends the stay");
        assert_eq!(
            relay_error("unknown session"),
            LiveError::Relay("unknown session".to_owned()),
            "every other refusal is a link that may be rejoined"
        );
        assert_eq!(LiveError::Revoked(revoked.to_owned()).to_string(), revoked);
    }

    #[test]
    fn presence_is_published_once_and_read_back() {
        let hub = Arc::new(craft_live::MockHub::new());
        let mut ann = room(&hub, "ann", Role::Edit, &workbook(&[("A1", "1")]));
        let mut bob = room(&hub, "bob", Role::Edit, &Workbook::new());
        bob.tick(&Workbook::new()).expect("pump").applied.expect("the room's document");

        let key = ann.replica.sheet_key("Sheet1").expect("the first sheet key");
        ann.announce(PresenceValue::Cursor(CellRef::parse("B2").expect("cell address"))).expect("presence");
        // The same value again is not a second frame.
        ann.announce(PresenceValue::Cursor(CellRef::parse("B2").expect("cell address"))).expect("presence");
        ann.announce_sheet("Sheet1").expect("sheet presence");
        let people = bob.participants();
        let ann_row = people.iter().find(|person| person.name == "ann").expect("ann is listed");
        assert_eq!(ann_row.at.as_deref(), Some("B2"));
        assert_eq!(ann_row.sheet.as_deref(), Some("Sheet1"), "the sheet a peer is looking at is read back");
        assert_eq!(ann_row.role, Role::Edit);
        assert_eq!(ann.replica.sheet_name(key), Some("Sheet1"));
    }

    #[test]
    fn an_inserted_sheet_and_its_cells_travel() {
        let hub = Arc::new(craft_live::MockHub::new());
        let mut ann = room(&hub, "ann", Role::Edit, &workbook(&[("A1", "1")]));
        let mut bob = room(&hub, "bob", Role::Edit, &Workbook::new());
        let joined = bob.tick(&Workbook::new()).expect("pump").applied.expect("the room's document");

        let mut two = joined.clone();
        two.sheets.push(Arc::new(Sheet::new("Data")));
        Arc::make_mut(&mut two.sheets[1]).set_cell(CellRef::parse("A1").expect("cell address"), cell("A1", "5"));
        assert!(ann.tick(&two).expect("feed").published);

        let seen = bob.tick(&joined).expect("pump").applied.expect("ann's structural set");
        assert_eq!(seen.sheets.len(), 2);
        assert_eq!(seen.sheets[1].name, "Data");
        assert_eq!(seen.sheets[1].cells.get(CellRef::parse("A1").expect("cell address")).map(|cell| cell.value.clone()), Some(Value::Number(5.0)));
    }

    #[test]
    fn formatting_and_a_merge_converge_between_two_editors() {
        let hub = Arc::new(craft_live::MockHub::new());
        let mut ann = room(&hub, "ann", Role::Edit, &workbook(&[("A1", "1"), ("A2", "2")]));
        let mut bob = room(&hub, "bob", Role::Edit, &Workbook::new());
        let joined = bob.tick(&Workbook::new()).expect("pump").applied.expect("the room's document");

        // Ann bolds A1 and merges A1:B1; both are new kinds of edit for the room's feed.
        let mut changed = joined.clone();
        let bold = changed.styles.intern(Style { font: gridcraft_engine::model::Font { bold: true, ..Default::default() }, ..Default::default() });
        let merged = RangeRef::new(CellRef::parse("A1").expect("a"), CellRef::parse("B1").expect("b"));
        let sheet = Arc::make_mut(&mut changed.sheets[0]);
        sheet.set_style(CellRef::parse("A1").expect("cell address"), bold);
        sheet.merges.push(merged);
        assert!(ann.tick(&changed).expect("feed").published);

        let seen = bob.tick(&joined).expect("pump").applied.expect("ann's formatting set");
        let bob_sheet = seen.sheets.first().expect("a sheet");
        let a1 = bob_sheet.cell(CellRef::parse("A1").expect("cell address")).expect("A1 survived the merge");
        assert!(seen.styles.get(a1.style).font.bold, "the bold style reached bob as a value, not an id");
        assert_eq!(bob_sheet.merges, vec![merged], "the merge reached bob");
    }

    #[test]
    fn a_conversation_resolves_and_only_an_editor_posts() {
        let hub = Arc::new(craft_live::MockHub::new());
        let mut ann = room(&hub, "ann", Role::Edit, &workbook(&[("A1", "1")]));
        let conversation = ann.conversation().expect("the room maps a conversation").expect("the hub has one");
        assert_eq!(ann.conversation_id(), Some(&conversation));
        ann.post_message("hello").expect("the editor posts");
        let posted = ann.messages().last().expect("the post is held");
        assert_eq!(posted.author, "ann");
        assert_eq!(posted.body, "hello");

        let mut viewer = room(&hub, "vic", Role::View, &Workbook::new());
        let _ = viewer.conversation().expect("the viewer maps the conversation too");
        assert_eq!(viewer.post_message("nope"), Err(LiveError::Viewer), "a viewer cannot post");
    }

    #[test]
    fn only_an_editor_mints_and_an_invite_previews() {
        let hub = Arc::new(craft_live::MockHub::new());
        let ann = room(&hub, "ann", Role::Edit, &workbook(&[("A1", "1")]));
        let (_, key) = ann.share(Access::View, None).expect("the editor mints an invite");
        let preview = Invites::arrive(&*hub, &key).expect("the link previews");
        assert!(preview.redeemable, "a fresh invite is redeemable");
        assert_eq!(preview.access, Access::View);
        assert_eq!(
            share_link("ws://relay/", ann.document(), &key),
            format!("gridcraft://live/room?relay=ws://relay/&invite={}", key.as_str()),
            "the share string names the relay, the room and the key"
        );

        // A viewer sees the room but may not share it; the transport refuses the same way.
        let viewer = room(&hub, "vic", Role::View, &Workbook::new());
        assert_eq!(viewer.share(Access::View, None), Err(LiveError::Viewer));
    }

    #[test]
    fn a_link_carries_its_expiry_and_the_editor_can_end_it() {
        let hub = Arc::new(craft_live::MockHub::new());
        let ann = room(&hub, "ann", Role::Edit, &workbook(&[("A1", "1")]));
        let (invite, key) = ann.share(Access::Edit, Some(60_000)).expect("the editor mints with an expiry");
        assert_eq!(invite.access, Access::Edit);
        assert_eq!(Invites::arrive(&*hub, &key).expect("the link previews").expires_at_ms, Some(60_000), "the expiry travels with the link");

        // Ending the link stops an unopened key from admitting; before that it redeems.
        assert_eq!(ann.end_invite(&invite.id), Ok(()));
        assert!(!Invites::arrive(&*hub, &key).expect("an ended link still previews").redeemable, "an ended link is not redeemable");
        assert_eq!(Invites::open(&*hub, &key, "bob"), Err(InviteError::Revoked), "and it refuses a redemption");

        // A viewer can neither mint nor end a link, and ending an unknown one is the relay's refusal.
        let viewer = room(&hub, "vic", Role::View, &Workbook::new());
        assert_eq!(viewer.end_invite(&invite.id), Err(LiveError::Viewer));
        assert!(ann.end_invite(&InviteId::new("no-such-invite")).is_err(), "an unknown invite is refused, not ignored");
    }

    #[test]
    fn a_cell_text_converges_through_the_text_surface() {
        let hub = Arc::new(craft_live::MockHub::new());
        let mut ann = room(&hub, "ann", Role::Edit, &workbook(&[("A1", "1")]));
        let mut bob = room(&hub, "bob", Role::Edit, &Workbook::new());
        let _ = bob.tick(&Workbook::new()).expect("pump").applied.expect("the room's document");
        let sheet = ann.replica.sheet_key("Sheet1").expect("the first sheet key");
        let at = CellRef::parse("A1").expect("cell address");

        // Both editors append to the same cell text; the engine orders the runs, neither is lost.
        assert!(ann.append_cell_text(sheet, at, "hel").expect("ann appends").is_some());
        assert!(bob.append_cell_text(sheet, at, "lo").expect("bob appends").is_some());
        let from_ann = ann.read_cell_text(sheet, at).expect("read").expect("a text");
        let from_bob = bob.read_cell_text(sheet, at).expect("read").expect("a text");
        assert_eq!(from_ann, from_bob, "both editors read the same merged text");
        assert!(from_ann == "hello" || from_ann == "lohel", "both runs survive: {from_ann}");

        // A pull mirrors the relay's text into each replica, and the two cells then agree.
        let ann_doc = ann.adopt_cell_text(sheet, at).expect("pull").expect("a text");
        let bob_doc = bob.adopt_cell_text(sheet, at).expect("pull").expect("a text");
        assert_eq!(value(&ann_doc, "A1"), Some(Value::text(from_ann.clone())));
        assert_eq!(value(&bob_doc, "A1"), Some(Value::text(from_ann)));
    }

    #[test]
    fn a_range_text_block_reaches_the_cells() {
        let hub = Arc::new(craft_live::MockHub::new());
        let mut ann = room(&hub, "ann", Role::Edit, &Workbook::new());
        let sheet = ann.replica.sheet_key("Sheet1").expect("the first sheet key");
        let range = RangeRef::parse("A1:B2").expect("a range address");
        assert!(ann.append_range_text(sheet, range, "x\ty\n1\t2").expect("append").is_some());
        assert_eq!(ann.read_range_text(sheet, range).expect("read").as_deref(), Some("x\ty\n1\t2"));
        let adopted = ann.adopt_range_text(sheet, range).expect("pull").expect("a block");
        assert_eq!(value(&adopted, "A1"), Some(Value::text("x")));
        assert_eq!(value(&adopted, "B2"), Some(Value::Number(2.0)));
    }

    #[test]
    fn a_viewer_may_read_but_not_write_a_text() {
        let hub = Arc::new(craft_live::MockHub::new());
        let mut ann = room(&hub, "ann", Role::Edit, &workbook(&[("A1", "1")]));
        let sheet = ann.replica.sheet_key("Sheet1").expect("the first sheet key");
        let at = CellRef::parse("A1").expect("cell address");
        ann.append_cell_text(sheet, at, "hi").expect("the editor writes");

        let mut viewer = room(&hub, "vic", Role::View, &Workbook::new());
        let _ = viewer.tick(&Workbook::new()).expect("pump").applied.expect("the room's document");
        let sheet = viewer.replica.sheet_key("Sheet1").expect("the first sheet key");
        assert_eq!(viewer.read_cell_text(sheet, at).expect("read").as_deref(), Some("hi"));
        assert_eq!(viewer.append_cell_text(sheet, at, "!"), Err(LiveError::Viewer), "a viewer cannot write a text");
    }

    #[test]
    fn a_formula_bar_cell_entry_replaces_the_drafts_run_and_converges() {
        let hub = Arc::new(craft_live::MockHub::new());
        let mut ann = room(&hub, "ann", Role::Edit, &workbook(&[("A1", "1")]));
        let mut bob = room(&hub, "bob", Role::Edit, &Workbook::new());
        let _ = bob.tick(&Workbook::new()).expect("pump").applied.expect("the room's document");
        let sheet = ann.replica.sheet_key("Sheet1").expect("the first sheet key");
        let at = CellRef::parse("A1").expect("cell address");
        let start = ann.version();

        // Ann enters `hel`, then re-enters the cell as `hello`: the second entry replaces the run
        // her first entry wrote instead of appending to it. Bob types into the same cell meanwhile.
        ann.set_cell_text(sheet, at, "hel").expect("ann's first entry");
        ann.set_cell_text(sheet, at, "hello").expect("ann's re-entry replaces her own run");
        bob.set_cell_text(sheet, at, "lo").expect("bob's entry");

        let from_ann = ann.read_cell_text(sheet, at).expect("read").expect("a text");
        let from_bob = bob.read_cell_text(sheet, at).expect("read").expect("a text");
        assert_eq!(from_ann, from_bob, "both editors read the same merged text");
        assert!(!from_ann.contains("helhello"), "the re-entry replaced the first run, it did not append: {from_ann}");
        assert!(from_ann.contains("hello") && from_ann.contains("lo"), "the peer's run survives beside ann's entry: {from_ann}");
        assert_eq!(ann.version(), start, "a text entry moves no ordered version");
        assert_eq!(bob.version(), start, "the peer's version is unchanged too");

        // Pulling the relay text mirrors it into each replica.
        let ann_doc = ann.adopt_cell_text(sheet, at).expect("pull").expect("a text");
        let bob_doc = bob.adopt_cell_text(sheet, at).expect("pull").expect("a text");
        assert_eq!(value(&ann_doc, "A1"), Some(Value::text(from_ann.clone())));
        assert_eq!(value(&bob_doc, "A1"), Some(Value::text(from_ann)));
    }

    #[test]
    fn a_formula_bar_range_entry_replaces_the_block() {
        let hub = Arc::new(craft_live::MockHub::new());
        let mut ann = room(&hub, "ann", Role::Edit, &Workbook::new());
        let sheet = ann.replica.sheet_key("Sheet1").expect("the first sheet key");
        let range = RangeRef::parse("A1:B2").expect("a range address");

        ann.set_range_text(sheet, range, "x\ty\n1\t2").expect("the first block");
        ann.set_range_text(sheet, range, "p\tq\n3\t4").expect("a re-entry replaces the block");
        assert_eq!(ann.read_range_text(sheet, range).expect("read").as_deref(), Some("p\tq\n3\t4"));
        let adopted = ann.adopt_range_text(sheet, range).expect("pull").expect("a block");
        assert_eq!(value(&adopted, "A1"), Some(Value::text("p")));
        assert_eq!(value(&adopted, "B2"), Some(Value::Number(4.0)));
    }

    #[test]
    fn a_commenter_reads_a_text_but_cannot_write_it() {
        let hub = Arc::new(craft_live::MockHub::new());
        let mut ann = room(&hub, "ann", Role::Edit, &workbook(&[("A1", "1")]));
        let sheet = ann.replica.sheet_key("Sheet1").expect("the first sheet key");
        let at = CellRef::parse("A1").expect("cell address");
        ann.set_cell_text(sheet, at, "hi").expect("the editor writes");

        let mut com = room(&hub, "com", Role::Comment, &Workbook::new());
        let _ = com.tick(&Workbook::new()).expect("pump").applied.expect("the room's document");
        let sheet = com.replica.sheet_key("Sheet1").expect("the first sheet key");
        assert_eq!(com.read_cell_text(sheet, at).expect("read").as_deref(), Some("hi"));
        assert_eq!(com.set_cell_text(sheet, at, "!"), Err(LiveError::Viewer), "a commenter cannot enter a cell text");
        let range = RangeRef::parse("A1:B1").expect("a range address");
        assert_eq!(com.set_range_text(sheet, range, "x\ty"), Err(LiveError::Viewer), "nor a range block");
    }

    #[test]
    fn a_formula_bar_entry_skips_the_ordered_feed_for_its_target() {
        let hub = Arc::new(craft_live::MockHub::new());
        let mut ann = room(&hub, "ann", Role::Edit, &workbook(&[("A1", "1")]));
        let mut bob = room(&hub, "bob", Role::Edit, &Workbook::new());
        let joined = bob.tick(&Workbook::new()).expect("pump").applied.expect("the room's document");
        let sheet = ann.replica.sheet_key("Sheet1").expect("the first sheet key");
        let at = CellRef::parse("A1").expect("cell address");
        let before = ann.version();

        // The formula bar commits locally and the shell enters the same string on the text
        // surface. The engine now carries the entry plus the automatic format the local parse
        // derived; the ordered feed must not replay either for that address.
        let mut committed = joined.clone();
        let bold = committed.styles.intern(Style { font: gridcraft_engine::model::Font { bold: true, ..Default::default() }, ..Default::default() });
        let mut written = cell("A1", "hello");
        written.style = bold;
        Arc::make_mut(&mut committed.sheets[0]).set_cell(at, written);
        ann.set_cell_text(sheet, at, "hello").expect("the formula-bar entry");

        let tick = ann.tick(&committed).expect("feed");
        assert!(!tick.published, "the entry's target is not replayed as an ordered set");
        assert_eq!(ann.version(), before, "the entry moves no ordered version");
        assert!(ann.text_targets.is_empty(), "the skip is spent by the tick");

        // The peer converges by reading the text surface, exactly as after any entry.
        assert_eq!(bob.read_cell_text(sheet, at).expect("read").as_deref(), Some("hello"));
        let adopted = bob.adopt_cell_text(sheet, at).expect("pull").expect("a text");
        assert_eq!(value(&adopted, "A1"), Some(Value::text("hello")));

        // The entry took no lock: the next ordered set still lands at the relay's head.
        let mut changed = adopted;
        Arc::make_mut(&mut changed.sheets[0]).set_cell(CellRef::parse("B1").expect("cell address"), cell("B1", "2"));
        assert!(bob.tick(&changed).expect("feed").published);
        assert_eq!(bob.version(), before + 1, "the text entry held no ordered slot");
    }

    #[test]
    fn a_text_edit_moves_no_version_and_takes_no_lock() {
        let hub = Arc::new(craft_live::MockHub::new());
        let mut ann = room(&hub, "ann", Role::Edit, &workbook(&[("A1", "1")]));
        let mut bob = room(&hub, "bob", Role::Edit, &Workbook::new());
        let joined = bob.tick(&Workbook::new()).expect("pump").applied.expect("the room's document");
        let sheet = ann.replica.sheet_key("Sheet1").expect("the first sheet key");
        let at = CellRef::parse("A1").expect("cell address");
        let before = ann.version();

        ann.set_cell_text(sheet, at, "abc").expect("a text entry");
        assert_eq!(ann.version(), before, "the text moves no ordered version");

        // The ordered journal is still free: bob's next set lands exactly one past the relay head.
        let mut changed = joined;
        Arc::make_mut(&mut changed.sheets[0]).set_cell(CellRef::parse("B1").expect("cell address"), cell("B1", "2"));
        assert!(bob.tick(&changed).expect("feed").published);
        assert_eq!(bob.version(), before + 1, "the text entry held no lock on the next ordered set");
    }

    #[test]
    fn a_share_link_round_trips_and_its_parameters_may_swap() {
        let hub = Arc::new(craft_live::MockHub::new());
        let ann = room(&hub, "ann", Role::Edit, &workbook(&[("A1", "1")]));
        let (_, key) = ann.share(Access::View, None).expect("the editor mints an invite");
        let link = share_link("ws://relay/", ann.document(), &key);
        let parsed = parse_share_link(&link).expect("the app's own link parses");
        assert_eq!(parsed.document, *ann.document());
        assert_eq!(parsed.relay, "ws://relay/");
        assert_eq!(parsed.key, key);

        // The host may reorder the parameters or add its own; the room, the relay and the key are
        // what the client reads, and the whitespace around a pasted link is not part of it.
        let reordered = format!(" gridcraft://live/room?invite={}&utm=mail&relay=ws://relay/ \n", key.as_str());
        assert_eq!(parse_share_link(&reordered).expect("the order does not matter"), parsed);
    }

    #[test]
    fn a_string_that_names_no_live_room_is_refused() {
        assert_eq!(parse_share_link("https://example.com/live/room").unwrap_err(), LinkError::NotLive);
        assert_eq!(parse_share_link("gridcraft://workbook").unwrap_err(), LinkError::NotLive, "a document URI is not a share link");
        assert_eq!(parse_share_link("gridcraft://live/").unwrap_err(), LinkError::NoRoom);
        assert_eq!(parse_share_link("gridcraft://live/?relay=ws://relay/&invite=k").unwrap_err(), LinkError::NoRoom);
        assert_eq!(parse_share_link("gridcraft://live/room?invite=k").unwrap_err(), LinkError::NoRelay);
        assert_eq!(parse_share_link("gridcraft://live/room?relay=&invite=k").unwrap_err(), LinkError::NoRelay);
        assert_eq!(parse_share_link("gridcraft://live/room?relay=ws://relay/").unwrap_err(), LinkError::NoKey);
        assert_eq!(LinkError::NoKey.to_string(), "the link carries no invite key");
    }

    #[test]
    fn a_guest_adopts_the_rooms_document_and_never_feeds_its_own_file() {
        let hub = Arc::new(craft_live::MockHub::new());
        let _ann = room(&hub, "ann", Role::Edit, &workbook(&[("A1", "1")]));

        let mut guest = LiveRoom::connect_guest(hub.clone(), DocumentId::new("room"), "alice", Role::Edit).expect("the guest joins");
        let adopted = guest.tick(&workbook(&[("B1", "mine")])).expect("pump").applied.expect("the room's document");
        assert_eq!(value(&adopted, "A1"), Some(Value::Number(1.0)), "the guest reads the room");
        assert_eq!(value(&adopted, "B1"), None, "a guest's own file never reaches the room");
        assert_eq!(guest.version(), 1, "the guest's file was not published");
        assert!(!guest.tick(&adopted).expect("a clean tick").published, "an adopted room is not fed back");
    }

    #[test]
    fn a_guest_in_an_empty_room_publishes_nothing_of_its_own() {
        let hub = Arc::new(craft_live::MockHub::new());
        let mut guest = LiveRoom::connect_guest(hub.clone(), DocumentId::new("room"), "alice", Role::Edit).expect("the guest joins");
        let adopted = guest.tick(&workbook(&[("A1", "secret")])).expect("pump").applied.expect("the empty room");
        assert_eq!(value(&adopted, "A1"), None, "an edit access guest still does not seed the room");
        assert_eq!(guest.version(), 0, "nothing was published");
    }

    /// The app's guest path over the real transport: a link an editor minted opens the room for a
    /// guest with no account, and an expired, revoked or unknown key is refused with the reason
    /// the join surface shows.
    mod guest {
        use super::*;

        const SECRET: &[u8] = b"gridcraft-app-guest-test";

        fn server(document: &str) -> (gridcraft_collab_server::Server, DocumentId) {
            let document = DocumentId::new(document);
            let relay = gridcraft_collab_server::LiveRelay::new(document.clone(), 100);
            let server = gridcraft_collab_server::Server::serve(relay, document.clone(), SECRET.to_vec()).expect("the relay binds");
            (server, document)
        }

        fn editor(server: &gridcraft_collab_server::Server, document: &DocumentId) -> LiveRoom {
            let claims = gridcraft_collab_server::Claims {
                sub: "ann".into(),
                app: gridcraft_collab_server::APP.into(),
                doc: document.as_str().to_owned(),
                role: Role::Edit,
                sid: "s-ann".into(),
                exp: u64::MAX,
            };
            let token = gridcraft_collab_server::auth::sign(&claims, SECRET).expect("the token signs");
            let relay: Arc<dyn Relay> =
                Arc::new(gridcraft_collab_server::RemoteSession::connect(&server.url(), &token, document.clone()).expect("the editor dials"));
            LiveRoom::connect(relay, document.clone(), "ann", Role::Edit, &workbook(&[("A1", "1")])).expect("the editor opens the room")
        }

        #[test]
        fn a_valid_link_opens_the_room_as_a_guest() {
            let (server, document) = server("book");
            let ann = editor(&server, &document);
            let (_, key) = ann.share(Access::View, None).expect("the editor mints");
            let link = share_link(&server.url(), &document, &key);

            let (mut guest, relay) = join_asked(&link, "alice").expect("the valid link opens");
            assert_eq!(relay, server.url(), "the surface hears the relay the link names");
            assert_eq!(guest.document(), &document);
            assert_eq!(guest.role(), Role::View, "the invite's access is the role, not the caller's");
            let adopted = guest.tick(&Workbook::new()).expect("pump").applied.expect("the room's document");
            assert_eq!(value(&adopted, "A1"), Some(Value::Number(1.0)), "the guest reads the room, not its own file");
            assert!(!guest.tick(&adopted).expect("a viewer's clean tick").published);
        }

        #[test]
        fn an_expired_link_is_refused_with_its_reason() {
            let (server, document) = server("book");
            let ann = editor(&server, &document);
            let (_, key) = ann.share(Access::Edit, Some(0)).expect("mint a link that is already expired");
            let link = share_link(&server.url(), &document, &key);
            assert_eq!(join_asked(&link, "alice").err().expect("an expired link"), GuestError::Refused("the invite has expired".to_owned()));
        }

        /// A guest editor whose link drops keeps the edits made while it was down: the rejoin
        /// catches up on the relay's tail and re-anchors the local write on top, so the host sees
        /// it as an ordinary last write.
        #[test]
        fn a_guest_editor_keeps_its_offline_edits_across_a_reconnect() {
            let (server, document) = server("book");
            let mut ann = editor(&server, &document);
            let (_, key) = ann.share(Access::Edit, None).expect("the host mints an edit link");
            let link = share_link(&server.url(), &document, &key);

            let (mut guest, _) = join_asked(&link, "alice").expect("the guest joins");
            let adopted = guest.tick(&Workbook::new()).expect("pump").applied.expect("the room's document");
            assert_eq!(value(&adopted, "A1"), Some(Value::Number(1.0)));

            guest.set_link(Link::Down);
            let ann_doc = workbook(&[("A1", "1"), ("A2", "ann")]);
            assert!(ann.tick(&ann_doc).expect("the host feeds").published, "the host writes while the guest is cut off");

            let mut local = adopted;
            Arc::make_mut(&mut local.sheets[0]).set_cell(CellRef::parse("B1").expect("cell address"), cell("B1", "guest"));
            assert_eq!(guest.tick(&local), Err(LiveError::NotLive(Link::Down)));

            let merged = guest.reconnect(&local).expect("the session resumes").expect("a merged document");
            assert_eq!(value(&merged, "A2"), Some(Value::text("ann")), "the host's write arrives");
            assert_eq!(value(&merged, "B1"), Some(Value::text("guest")), "the guest's offline edit survives");
            let seen = ann.tick(&ann_doc).expect("pump").applied.expect("the guest's set");
            assert_eq!(value(&seen, "B1"), Some(Value::text("guest")), "the host receives the offline edit");
        }

        #[test]
        fn a_revoked_link_is_refused_with_its_reason() {
            let (server, document) = server("book");
            let ann = editor(&server, &document);
            let (invite, key) = ann.share(Access::Edit, None).expect("mint");
            ann.end_invite(&invite.id).expect("the editor ends the link");
            let link = share_link(&server.url(), &document, &key);
            assert_eq!(join_asked(&link, "alice").err().expect("a revoked link"), GuestError::Refused("the invite was revoked".to_owned()));
        }

        #[test]
        fn an_unknown_key_or_a_broken_link_is_refused_before_any_dial() {
            let (server, document) = server("book");
            let _ann = editor(&server, &document);
            let link = format!("gridcraft://live/book?relay={}&invite=no-such-key", server.url());
            assert_eq!(
                join_share_link(&link, "alice").err().expect("an unknown key"),
                GuestError::Refused("the relay does not know this link's key".to_owned())
            );
            assert_eq!(join_share_link("gridcraft://workbook", "alice").err().expect("not a link"), GuestError::Link(LinkError::NotLive));
        }

        /// A guest editor shares from inside the room: the mint rides the guest's own admitted
        /// session, so no cabinet token is involved, and the link it composes names the relay the
        /// join actually dialled.
        #[test]
        fn a_guest_editor_mints_a_link_that_names_the_rooms_relay() {
            let (server, document) = server("book");
            let ann = editor(&server, &document);
            let (_, key) = ann.share(Access::Edit, None).expect("the host mints an edit link");
            let address = parse_share_link(&share_link(&server.url(), &document, &key)).expect("the host's link parses");

            let guest = join_share_link(&share_link(&server.url(), &document, &key), "alice").expect("the guest joins");
            assert_eq!(guest.role(), Role::Edit, "the invite's access is the guest's role");

            let (invite, guest_key) = guest.share(Access::View, None).expect("a guest editor mints without a cabinet token");
            assert_eq!(invite.document, document);
            let link = share_link(&address.relay, guest.document(), &guest_key);
            assert_eq!(parse_share_link(&link).expect("the composed link parses").relay, server.url(), "the link names the relay the room dialled");

            let mut second = join_share_link(&link, "bob").expect("the guest's own link opens");
            assert_eq!(second.role(), Role::View, "the second guest joins as the link grants");
            let adopted = second.tick(&Workbook::new()).expect("pump").applied.expect("the room's document");
            assert_eq!(value(&adopted, "A1"), Some(Value::Number(1.0)), "the invited guest reads the room");
        }

        /// The host revokes the grant while the guest's room is open: the next pump is not a
        /// broken link but a closed room, and the relay's own reason travels on the refusal.
        #[test]
        fn a_grant_revoked_during_the_stay_ends_the_room_with_its_reason() {
            let (server, document) = server("book");
            let claims = gridcraft_collab_server::Claims {
                sub: "ann".into(),
                app: gridcraft_collab_server::APP.into(),
                doc: document.as_str().to_owned(),
                role: Role::Edit,
                sid: "s-ann".into(),
                exp: u64::MAX,
            };
            let token = gridcraft_collab_server::auth::sign(&claims, SECRET).expect("the token signs");
            let host = gridcraft_collab_server::RemoteSession::connect(&server.url(), &token, document.clone()).expect("the host dials");
            let _ = SessionContract::join(&host, &document, &JoinRequest { display: "ann".into(), role: Role::Edit, resume: Join::New })
                .expect("the host joins");
            let (_, key) = Invites::mint(&host, &document, Access::Edit, None).expect("the host mints");

            // The guest's own dial and redemption, so the grant id is the one the test revokes.
            let (session, preview) = gridcraft_collab_server::RemoteSession::connect_guest(&server.url(), key.as_str()).expect("the guest dials");
            let OpenOutcome::Granted(grant) = Invites::open(&session, &key, "alice").expect("alice redeems") else {
                panic!("the first redemption grants");
            };
            let mut guest = LiveRoom::connect_guest(Arc::new(session), preview.document.clone(), "alice", Role::Edit).expect("the guest joins");
            guest.tick(&Workbook::new()).expect("pump");
            assert_eq!(guest.link(), Link::Live, "the guest's room is up before the grant ends");

            Invites::revoke_grant(&host, &grant.id).expect("the host ends the grant");
            match guest.tick(&Workbook::new()) {
                Err(LiveError::Revoked(reason)) => assert!(reason.contains("revoked"), "the relay's reason travels: {reason}"),
                other => panic!("a revoked grant must close the room, not break the link: {other:?}"),
            }
        }
    }
}
