//! The browser's live room (`collab` feature): an async WebSocket client over the relay protocol
//! (`gridcraft-collab-server`) that joins `?room=<id>`, pumps the tail, feeds local changes,
//! publishes presence and commits the room's `.xlsx`. The token travels in the handshake query
//! (a browser socket cannot set Authorization); the adapter's `Replica` is the document seam. A
//! viewer never submits and `collab::refuse_viewer_edit` refuses its edits.

use std::cell::RefCell;
use std::collections::{BTreeMap, VecDeque};
use std::rc::Rc;

use craft_live::{DocumentId, PeerPresence, Role, SessionId};
use gridcraft_collab_adapter::{CHANGE_LOCK_MS, CHANGE_SCOPE, Op, PresenceKind, PresenceValue, Recalc, Replica, RoleWrite, SheetKey, ops_between};
use gridcraft_collab_server::protocol::{self, Call, EntryDto, Reply, Request, Response, Resume};
use gridcraft_collab_server::{assemble_parts, command_tail};
use gridcraft_engine::core::RangeRef;
use gridcraft_engine::model::Workbook;
use gridcraft_ui_egui::collab::{Access, Join, Participant, Share, View};
use wasm_bindgen::JsCast as _;
use wasm_bindgen::closure::Closure;

/// What the page hands the room: room id, relay base URL, one credential (token or invite key).
#[derive(Clone, Debug)]
pub struct Config {
    pub room: String,
    pub relay: String,
    pub token: Option<String>,
    pub invite: Option<String>,
}

enum Incoming {
    Open,
    Message(String),
    Closed,
    Error,
}

enum Pending {
    Join { resumed: bool },
    Open,
    Acquire { ops: Vec<Op> },
    Submit { ops: Vec<Op>, recalc: Recalc },
    Release,
    Publish,
    Subscribe,
    Snapshot,
}

pub struct Room {
    document: DocumentId,
    actor: String,
    relay: String,
    ws_url: String,
    invite: Option<String>,
    ws: Option<web_sys::WebSocket>,
    hooks: Vec<Closure<dyn FnMut(web_sys::Event)>>,
    onmessage: Option<Closure<dyn FnMut(web_sys::MessageEvent)>>,
    events: Rc<RefCell<VecDeque<Incoming>>>,
    ctx: egui::Context,
    next_id: u64,
    pending: BTreeMap<u64, Pending>,
    parts: BTreeMap<u64, Vec<Reply>>,
    hello: bool,
    connected: bool,
    joined: bool,
    session: Option<SessionId>,
    role: Option<Role>,
    replica: Option<Replica>,
    adopt_after_submit: bool,
    fatal: Option<String>,
    error: Option<String>,
    tick_count: u32,
    announced: BTreeMap<PresenceKind, PresenceValue>,
    presence: Vec<PeerPresence>,
}

impl Room {
    pub fn new(config: Config, name: String, ctx: egui::Context) -> Room {
        let credential = config.token.or(config.invite.clone());
        let ws_url = credential.as_ref().map(|credential| {
            format!("{}/room/{}?token={}", config.relay.trim_end_matches('/'), encode_component(&config.room), encode_component(credential))
        });
        let mut room = Room {
            document: DocumentId::new(config.room),
            actor: name,
            relay: config.relay,
            ws_url: ws_url.unwrap_or_default(),
            invite: config.invite,
            ws: None,
            hooks: Vec::new(),
            onmessage: None,
            events: Rc::new(RefCell::new(VecDeque::new())),
            ctx,
            next_id: 1,
            pending: BTreeMap::new(),
            parts: BTreeMap::new(),
            hello: false,
            connected: false,
            joined: false,
            session: None,
            role: None,
            replica: None,
            adopt_after_submit: false,
            fatal: None,
            error: None,
            tick_count: 0,
            announced: BTreeMap::new(),
            presence: Vec::new(),
        };
        if room.ws_url.is_empty() {
            room.fatal = Some("the room URL carries no token or invite key".to_owned());
        } else {
            room.open_socket();
        }
        room
    }

    fn open_socket(&mut self) {
        if self.fatal.is_some() || self.ws.is_some() || self.ws_url.is_empty() {
            return;
        }
        let ws = match web_sys::WebSocket::new(&self.ws_url) {
            Ok(ws) => ws,
            Err(error) => {
                self.fatal = Some(format!("the relay socket could not open: {error:?}"));
                return;
            }
        };
        let events = self.events.clone();
        let ctx = self.ctx.clone();
        let onopen = Closure::<dyn FnMut(web_sys::Event)>::new(move |_| {
            events.borrow_mut().push_back(Incoming::Open);
            ctx.request_repaint();
        });
        ws.set_onopen(Some(onopen.as_ref().unchecked_ref()));
        let events = self.events.clone();
        let ctx = self.ctx.clone();
        let onmessage = Closure::<dyn FnMut(web_sys::MessageEvent)>::new(move |event: web_sys::MessageEvent| {
            if let Some(text) = event.data().as_string() {
                events.borrow_mut().push_back(Incoming::Message(text));
            }
            ctx.request_repaint();
        });
        ws.set_onmessage(Some(onmessage.as_ref().unchecked_ref()));
        let mut hooks: Vec<Closure<dyn FnMut(web_sys::Event)>> = vec![onopen];
        for closed in [false, true] {
            let events = self.events.clone();
            let ctx = self.ctx.clone();
            let hook = Closure::<dyn FnMut(web_sys::Event)>::new(move |_: web_sys::Event| {
                events.borrow_mut().push_back(if closed { Incoming::Closed } else { Incoming::Error });
                ctx.request_repaint();
            });
            if closed {
                ws.set_onclose(Some(hook.as_ref().unchecked_ref()));
            } else {
                ws.set_onerror(Some(hook.as_ref().unchecked_ref()));
            }
            hooks.push(hook);
        }
        self.ws = Some(ws);
        self.hooks = hooks;
        self.onmessage = Some(onmessage);
        self.hello = false;
    }

    fn drop_socket(&mut self, close: bool) {
        if let Some(ws) = self.ws.take() {
            ws.set_onopen(None);
            ws.set_onmessage(None);
            ws.set_onerror(None);
            ws.set_onclose(None);
            if close {
                let _ = ws.close();
            }
        }
        self.hooks.clear();
        self.onmessage = None;
        self.connected = false;
        self.joined = false;
        self.hello = false;
        self.pending.clear();
        self.parts.clear();
        self.announced.clear();
        self.adopt_after_submit = false;
    }

    fn send(&mut self, call: Call, waiting: Pending) -> bool {
        let Some(ws) = &self.ws else { return false };
        let id = self.next_id;
        self.next_id = self.next_id.saturating_add(1);
        let Ok(json) = serde_json::to_string(&Request { id, call }) else { return false };
        if ws.send_with_str(&json).is_err() {
            self.drop_socket(true);
            return false;
        }
        self.pending.insert(id, waiting);
        true
    }

    fn send_join(&mut self) {
        let resumed = self.session.is_some();
        let resume = match &self.session {
            Some(session) => Resume::Session { session: session.as_str().to_owned() },
            None => Resume::New,
        };
        let call = Call::Join { document: self.document.as_str().to_owned(), display: self.actor.clone(), role: "edit".to_owned(), resume };
        self.send(call, Pending::Join { resumed });
    }

    fn say_hello(&mut self) {
        if self.hello {
            return;
        }
        self.hello = true;
        if let Some(key) = self.invite.clone() {
            self.send(Call::Open { key, redeemer: self.actor.clone() }, Pending::Open);
        } else {
            self.send_join();
        }
    }

    fn on_event(&mut self, incoming: Incoming, engine: Option<&Workbook>) -> Option<Workbook> {
        match incoming {
            Incoming::Open => {
                self.connected = true;
                self.hello = false;
                self.say_hello();
            }
            Incoming::Message(text) => match serde_json::from_str::<Response>(&text) {
                Ok(response) => return self.on_response(response, engine),
                Err(error) => log::warn!("collab: relay message did not decode: {error}"),
            },
            Incoming::Closed | Incoming::Error => {
                if self.ws.is_some() {
                    self.drop_socket(true);
                    if self.session.is_some() {
                        self.error = Some("the live link dropped".to_owned());
                    }
                }
            }
        }
        None
    }

    fn on_response(&mut self, response: Response, engine: Option<&Workbook>) -> Option<Workbook> {
        match response {
            Response::Error { id, kind, message } => {
                let pending = self.pending.remove(&id);
                self.parts.remove(&id);
                let text = if kind == "revoked" { format!("{kind}: {message}") } else { message };
                if kind == "revoked" {
                    self.fatal = Some(text);
                    self.drop_socket(true);
                } else if kind == "unknown_session" && matches!(pending, Some(Pending::Join { .. })) {
                    self.session = None;
                    self.replica = None;
                    self.drop_socket(true);
                    self.tick_count = 0;
                } else if matches!(pending, Some(Pending::Join { .. } | Pending::Open) | None) && !self.joined {
                    self.fatal = Some(text);
                    self.drop_socket(true);
                } else {
                    self.error = Some(format!("{kind}: {text}"));
                }
                None
            }
            Response::Ok { id, reply } => {
                if matches!(reply, Reply::SnapshotPart { .. } | Reply::EntryPart { .. }) {
                    self.parts.entry(id).or_default().push(reply);
                    return None;
                }
                let pending = self.pending.remove(&id)?;
                let parts = self.parts.remove(&id).unwrap_or_default();
                self.apply_reply(pending, reply, parts, engine)
            }
        }
    }

    fn apply_reply(&mut self, pending: Pending, reply: Reply, parts: Vec<Reply>, engine: Option<&Workbook>) -> Option<Workbook> {
        match (pending, reply) {
            (Pending::Open, Reply::Opened { .. }) => {
                self.send_join();
                None
            }
            (Pending::Join { resumed }, Reply::Joined { session, peer, tail, .. }) => {
                self.on_joined(session, &peer.role, tail, parts, resumed, engine)
            }
            (Pending::Acquire { ops }, Reply::Lock { .. }) => {
                self.send_submit(ops);
                None
            }
            (Pending::Submit { ops, recalc }, Reply::Sequence { sequence }) => self.on_sequenced(ops, sequence, recalc),
            (Pending::Subscribe, Reply::Tail { entries, .. }) => self.on_tail(entries, parts),
            (Pending::Snapshot, Reply::Presence { peers }) => {
                self.presence = peers.iter().filter_map(|peer| protocol::presence_in(peer).ok()).collect();
                None
            }
            _ => None,
        }
    }

    fn entries(tail: &[EntryDto], parts: Vec<Reply>) -> Result<Vec<craft_live::Entry>, String> {
        let mut entries = assemble_parts(parts)?;
        for dto in tail {
            entries.push(protocol::entry_in(dto)?);
        }
        Ok(entries)
    }

    fn on_joined(
        &mut self,
        session: String,
        role_name: &str,
        tail: Vec<EntryDto>,
        parts: Vec<Reply>,
        resumed: bool,
        engine: Option<&Workbook>,
    ) -> Option<Workbook> {
        let role = protocol::role_in(role_name).unwrap_or(Role::View);
        self.role = Some(role);
        self.session = Some(SessionId::new(session));
        let entries = Self::entries(&tail, parts).unwrap_or_else(|error| {
            self.error = Some(error);
            Vec::new()
        });
        let remote = !entries.is_empty();
        let mut replica = self.replica.take().unwrap_or_else(|| Replica::blank(self.actor.clone(), role));
        if remote && let Err(error) = replica.apply_entries(&command_tail(&entries)) {
            self.error = Some(error.to_string());
        }
        self.replica = Some(replica);
        self.joined = true;
        self.connected = true;
        self.hello = true;
        self.announced.clear();
        if resumed {
            let local = if role.can_write() {
                engine
                    .and_then(|engine| {
                        let replica = self.replica.as_ref()?;
                        Some(ops_between(replica.workbook(), replica.sheet_keys(), replica.next_sheet_key().0, engine))
                    })
                    .unwrap_or_default()
            } else {
                Vec::new()
            };
            if !local.is_empty() {
                self.adopt_after_submit = true;
                self.send_acquire(local);
                return None;
            }
            return self.replica.as_ref().map(|replica| replica.workbook().clone());
        }
        if remote || !role.can_write() {
            return self.replica.as_ref().map(|replica| replica.workbook().clone());
        }
        None
    }

    fn on_tail(&mut self, tail: Vec<EntryDto>, parts: Vec<Reply>) -> Option<Workbook> {
        let entries = match Self::entries(&tail, parts) {
            Ok(entries) => entries,
            Err(error) => {
                self.error = Some(error);
                return None;
            }
        };
        if entries.is_empty() {
            return None;
        }
        let outcome = self.replica.as_mut()?.apply_entries(&command_tail(&entries));
        match outcome {
            Ok(applied) if applied.iter().any(|step| !step.duplicate) => self.replica.as_ref().map(|replica| replica.workbook().clone()),
            Ok(_) => None,
            Err(error) => {
                self.error = Some(error.to_string());
                None
            }
        }
    }

    fn send_submit(&mut self, ops: Vec<Op>) {
        let (Some(replica), Some(session)) = (self.replica.as_ref(), self.session.clone()) else { return };
        let (body, recalc) = match replica.proposal(&self.actor, ops.clone()) {
            Ok(proposal) => proposal,
            Err(error) => {
                self.error = Some(error.to_string());
                return;
            }
        };
        let call =
            Call::Submit { document: self.document.as_str().to_owned(), session: session.as_str().to_owned(), body: protocol::body_out(&body) };
        self.send(call, Pending::Submit { ops, recalc });
    }

    fn send_acquire(&mut self, ops: Vec<Op>) {
        let Some(session) = self.session.clone() else { return };
        let call = Call::Acquire {
            document: self.document.as_str().to_owned(),
            session: session.as_str().to_owned(),
            scope: CHANGE_SCOPE.to_owned(),
            ttl_ms: CHANGE_LOCK_MS,
        };
        self.send(call, Pending::Acquire { ops });
    }

    fn on_sequenced(&mut self, ops: Vec<Op>, sequence: u64, recalc: Recalc) -> Option<Workbook> {
        let adopted = match self.replica.as_mut() {
            Some(replica) => match replica.apply_sequenced_with(&self.actor, ops, sequence, Some(recalc)) {
                Ok(_) if self.adopt_after_submit => {
                    self.adopt_after_submit = false;
                    Some(replica.workbook().clone())
                }
                Ok(_) => None,
                Err(error) => {
                    log::debug!("collab: the set did not apply locally: {error}");
                    None
                }
            },
            None => None,
        };
        if let Some(session) = self.session.clone() {
            let call =
                Call::Release { document: self.document.as_str().to_owned(), session: session.as_str().to_owned(), scope: CHANGE_SCOPE.to_owned() };
            self.send(call, Pending::Release);
        }
        adopted
    }

    pub fn tick(&mut self, engine: Option<&Workbook>, sheet: Option<&str>, selection: Option<RangeRef>) -> Option<Workbook> {
        self.tick_count = self.tick_count.wrapping_add(1);
        let incoming: Vec<Incoming> = std::mem::take(&mut *self.events.borrow_mut()).into_iter().collect();
        let mut adopt = None;
        for event in incoming {
            if let Some(workbook) = self.on_event(event, engine) {
                adopt = Some(workbook);
            }
        }
        if self.fatal.is_some() {
            return adopt;
        }
        if self.ws.is_none() {
            if self.tick_count.is_multiple_of(4) {
                self.open_socket();
            }
            return adopt;
        }
        if !self.joined {
            return adopt;
        }
        let version = self.replica.as_ref().map(Replica::version).unwrap_or(0);
        let busy = self.pending.values().any(|pending| matches!(pending, Pending::Acquire { .. } | Pending::Submit { .. }));
        let subscribing = self.pending.values().any(|pending| matches!(pending, Pending::Subscribe));
        if !busy
            && !subscribing
            && let Some(session) = self.session.clone()
        {
            let call = Call::Subscribe { document: self.document.as_str().to_owned(), session: session.as_str().to_owned(), after: version };
            self.send(call, Pending::Subscribe);
        }
        if adopt.is_some() {
            return adopt;
        }
        self.publish_presence(sheet, selection);
        self.poll_presence();
        if let Some(engine) = engine
            && !busy
            && self.role.is_some_and(RoleWrite::can_write)
        {
            let ops = match self.replica.as_ref() {
                Some(replica) => ops_between(replica.workbook(), replica.sheet_keys(), replica.next_sheet_key().0, engine),
                None => Vec::new(),
            };
            if !ops.is_empty() {
                self.send_acquire(ops);
            }
        }
        adopt
    }

    fn publish_presence(&mut self, sheet: Option<&str>, selection: Option<RangeRef>) {
        let mut values = Vec::new();
        if let (Some(sheet), Some(replica)) = (sheet, self.replica.as_ref())
            && let Some(key) = replica.sheet_key(sheet)
        {
            values.push(PresenceValue::Sheet(key));
        }
        if let Some(selection) = selection {
            values.push(PresenceValue::Selection(selection));
        }
        let Some(session) = self.session.clone() else { return };
        for value in values {
            if self.announced.get(&value.kind()) == Some(&value) {
                continue;
            }
            let Ok((kind, payload)) = value.to_payload() else { continue };
            let call = Call::Publish {
                document: self.document.as_str().to_owned(),
                session: session.as_str().to_owned(),
                kind,
                payload: protocol::encode(&payload),
            };
            if self.send(call, Pending::Publish) {
                self.announced.insert(value.kind(), value);
            }
        }
    }

    fn poll_presence(&mut self) {
        if !self.tick_count.is_multiple_of(4) && !self.presence.is_empty() {
            return;
        }
        if self.pending.values().any(|pending| matches!(pending, Pending::Snapshot)) {
            return;
        }
        self.send(Call::Snapshot { document: self.document.as_str().to_owned() }, Pending::Snapshot);
    }

    /// The room's `.xlsx` commit (`Replica::commit`); the Save path downloads these bytes.
    pub fn commit(&self) -> Option<Vec<u8>> {
        self.replica.as_ref().and_then(|replica| replica.commit().ok()).map(|commit| commit.bytes)
    }

    pub fn view(&self, open: bool) -> View {
        if self.fatal.is_some() || (self.session.is_none() && self.replica.is_none()) {
            let reason = self.fatal.clone().or_else(|| self.error.clone());
            let mut surface = View::join_surface();
            surface.me = self.actor.clone();
            surface.join = Some(Join { link: self.relay.clone(), pending: reason.is_none(), error: reason, ended: false });
            return surface;
        }
        let connected = self.connected && self.joined;
        let participants = self.participants();
        View {
            document: self.document.as_str().to_owned(),
            me: self.actor.clone(),
            access: self.role.map(access_of).unwrap_or(Access::View),
            connected,
            version: self.replica.as_ref().map_or(0, Replica::version),
            stale: !connected && !participants.is_empty(),
            participants,
            open,
            share: Share::default(),
            conversation: None,
            join: None,
            notice: None,
            dismiss_notice: false,
        }
    }

    fn participants(&self) -> Vec<Participant> {
        let mut rows: BTreeMap<String, (Participant, u8)> = BTreeMap::new();
        for presence in &self.presence {
            let row = rows.entry(presence.peer.display.clone()).or_insert_with(|| {
                (Participant { name: presence.peer.display.clone(), access: access_of(presence.peer.role), at: None, sheet: None }, 0)
            });
            let Some(value) = PresenceValue::from_payload(&presence.kind, &presence.payload) else { continue };
            if let PresenceValue::Sheet(key) = value {
                row.0.sheet = Some(self.sheet_label(key));
                continue;
            }
            let rank = presence_rank(value.kind());
            if rank >= row.1 {
                row.0.at = Some(self.describe(value));
                row.1 = rank;
            }
        }
        let mut out: Vec<Participant> = rows.into_values().map(|(participant, _)| participant).collect();
        out.sort_by(|left, right| left.name.cmp(&right.name));
        out
    }

    fn sheet_label(&self, key: SheetKey) -> String {
        self.replica.as_ref().and_then(|replica| replica.sheet_name(key).map(str::to_owned)).unwrap_or_else(|| format!("sheet {}", key.0))
    }

    fn describe(&self, value: PresenceValue) -> String {
        match value {
            PresenceValue::Sheet(key) => self.sheet_label(key),
            PresenceValue::Cursor(at) => at.a1(),
            PresenceValue::Selection(range) => range.a1(),
            PresenceValue::Viewport { top, .. } => top.a1(),
        }
    }
}

fn access_of(role: Role) -> Access {
    match role {
        Role::Edit => Access::Edit,
        Role::Comment => Access::Comment,
        Role::View => Access::View,
    }
}

fn presence_rank(kind: PresenceKind) -> u8 {
    match kind {
        PresenceKind::Cursor => 3,
        PresenceKind::Selection => 2,
        PresenceKind::ActiveSheet => 1,
        PresenceKind::Viewport => 0,
    }
}

fn encode_component(text: &str) -> String {
    text.bytes()
        .map(|byte| if byte.is_ascii_alphanumeric() || b"-_.~".contains(&byte) { char::from(byte).to_string() } else { format!("%{byte:02X}") })
        .collect()
}
