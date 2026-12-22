//! The contract over one authoritative replica: sessions, locks, ordered change sets, ephemeral
//! presence and one-time-key invites. The relay owns the order; the adapter owns the document.

use std::collections::{BTreeMap, VecDeque};
use std::path::Path;
use std::sync::{Mutex, MutexGuard};

use craft_live::{
    Access, Body, ConversationError, ConversationId, Conversations, DocumentId, ElementId, Entry, Frame, Grant, GrantId, Invite, InviteError,
    InviteId, InviteKey, Invites, Join, JoinRequest, Joined, Lock, Message, OpenOutcome, Peer, PeerId, PeerPresence, Presence, PresenceError,
    Preview, RelayId, ReplicaId, RgaEngine, Scope, Sequence, Session, SessionError, SessionId, TextEngine, TextError, TextId, TextOp, TextState,
    Texts,
};
use gridcraft_collab_adapter::{ApplyError, ChangeSet, EditError, Proposal, Replica, Role, Snapshot};
use serde::{Deserialize, Serialize};

use crate::frame_of;
use crate::health::{Counters, Health, JournalHealth, StoreHealth, StoreState};
use crate::store::{Restored, Store, StoreError};

#[derive(Clone)]
struct Admitted {
    peer: Peer,
    replica: ReplicaId,
    ack: u64,
    sid: String,
}

struct Held {
    session: SessionId,
    expires_at_ms: u64,
}

/// The room's log on disk, plus the first write that failed. A room whose journal cannot take a
/// set refuses every later write instead of acknowledging a version that a restart would not find:
/// recovering to the last stored version and letting the host restart is the only outcome that
/// keeps the contract's "nothing acknowledged is lost" promise.
struct Durable {
    store: Store,
    broken: Option<String>,
}

/// One invite as the relay holds it: the public [`Invite`], its one-time secret and the
/// redemption it produced, if any. A redemption outlives the key, so `revoke` and expiry
/// stop new `open`s without touching `grant` (RFC-0020 invite guarantees).
struct InviteRecord {
    invite: Invite,
    key: String,
    redeemed_by: Option<String>,
    grant: Option<GrantId>,
    revoked: bool,
}

/// One durable text record. The contract keeps [`TextState`] opaque — it has no wire form and no
/// constructor — so the log keeps the operations the relay merged and the reference engine rebuilds
/// the same state from them on open: the engine's state is its operation log, appended in the same
/// order. A text op moves no version, so a record names no version either.
#[derive(Clone, Debug, Serialize, Deserialize)]
enum StoredText {
    /// The text exists now; it is created before any operation names it.
    Create {
        text: String,
    },
    Insert {
        text: String,
        replica: u64,
        counter: u64,
        after: Option<(u64, u64)>,
        ch: char,
    },
    Delete {
        text: String,
        replica: u64,
        counter: u64,
    },
}

impl StoredText {
    fn text(&self) -> &str {
        match self {
            StoredText::Create { text } | StoredText::Insert { text, .. } | StoredText::Delete { text, .. } => text,
        }
    }

    /// The operation this record carries, or `None` for the creation.
    fn op(&self) -> Option<TextOp> {
        match self {
            StoredText::Create { .. } => None,
            StoredText::Insert { replica, counter, after, ch, .. } => Some(TextOp::Insert {
                id: ElementId { replica: ReplicaId(*replica), counter: *counter },
                after: after.map(|(replica, counter)| ElementId { replica: ReplicaId(replica), counter }),
                text: *ch,
            }),
            StoredText::Delete { replica, counter, .. } => Some(TextOp::Delete { id: ElementId { replica: ReplicaId(*replica), counter: *counter } }),
        }
    }

    fn from_op(text: &str, op: &TextOp) -> StoredText {
        match op {
            TextOp::Insert { id, after, text: ch } => StoredText::Insert {
                text: text.to_owned(),
                replica: id.replica.0,
                counter: id.counter,
                after: after.map(|after| (after.replica.0, after.counter)),
                ch: *ch,
            },
            TextOp::Delete { id } => StoredText::Delete { text: text.to_owned(), replica: id.replica.0, counter: id.counter },
        }
    }
}

/// The finished submissions a room remembers, bounded to the retry window. A name is the client's
/// content-addressed label for a chunked set; a retry under the same cabinet session and name is
/// answered with the version the set landed on instead of authoring it again. The table is durable
/// because a retry can arrive after the host restarted and the client's old session is gone.
const KEPT_NAMES: usize = 64;

struct JournalEntry {
    version: u64,
    change: ChangeSet,
    /// The set's encoded length, so the compaction can subtract exactly what it evicts without
    /// re-encoding a set it already wrote once.
    bytes: u64,
}

/// The room's chat record. Message ids start at 1, so `read(None)` returns the whole record and
/// `read(Some(id))` is the exact cursor a client holds: everything after `id`.
struct ConversationRecord {
    next: u64,
    messages: Vec<Message>,
}

impl Default for ConversationRecord {
    fn default() -> Self {
        ConversationRecord { next: 1, messages: Vec::new() }
    }
}

struct State {
    document: DocumentId,
    relay: RelayId,
    replica: Replica,
    /// A second replica kept one step behind the journal base. It applies each set the journal
    /// evicts, so the relay can hand a snapshot of the compacted state to a client that fell
    /// below the journal without replaying sets it no longer holds.
    base_replica: Replica,
    head: u64,
    /// The last compacted version. The journal's oldest entry is `base + 1`; a client that asks
    /// for a version at or below this one is caught up with a snapshot.
    base: u64,
    max_journal: usize,
    /// The most snapshot bytes one part carries. A snapshot of more than this is handed out as
    /// several parts, each small enough for a single transport frame.
    max_snapshot_part: usize,
    max_change_part: usize,
    now_ms: u64,
    next_session: u64,
    next_replica: u64,
    sessions: BTreeMap<SessionId, Admitted>,
    locks: BTreeMap<Scope, Held>,
    presence: BTreeMap<(SessionId, String), Vec<u8>>,
    next_invite: u64,
    next_grant: u64,
    invites: BTreeMap<InviteId, InviteRecord>,
    grants: BTreeMap<GrantId, Grant>,
    conversations: BTreeMap<ConversationId, ConversationRecord>,
    /// The lock-free text surface: one opaque engine state per text id, never part of a version.
    engine: RgaEngine,
    texts: BTreeMap<TextId, TextState>,
    /// The text records as the log holds them. Compaction rewrites them, and a restore replays
    /// them in order, so the room reads back the same strings it merged before the restart.
    text_log: Vec<StoredText>,
    /// Finished chunked submissions, keyed by the cabinet session and the client's name, at the
    /// version each landed on. Durable, so a retry after a restart does not apply the set twice.
    names: BTreeMap<(String, String), u64>,
    journal: VecDeque<JournalEntry>,
    /// The bytes the retained journal encodes to. Compaction subtracts what it evicts, so the
    /// health surface reports the tail's size without walking the queue.
    journal_bytes: u64,
    /// The last version a client was told was stored. A restart restores exactly this position.
    durable_version: u64,
    /// Bytes the reader dropped when the room opened because they did not form a complete record.
    torn_tail: u64,
    /// Monotonic counters since the room was opened; the health surface renders them.
    counters: Counters,
    /// The log behind the journal, when the room was opened on a path. Without it the room lives
    /// in memory only, as a test relay and an embedder that persists elsewhere choose.
    store: Option<Durable>,
}

impl State {
    fn blank(document: DocumentId, max_journal: usize, max_snapshot_part: usize, max_change_part: usize) -> State {
        let relay = RelayId::new(format!("relay:{document}"));
        State {
            document,
            relay,
            replica: Replica::blank("relay", Role::Edit),
            base_replica: Replica::blank("relay", Role::Edit),
            head: 0,
            base: 0,
            max_journal: max_journal.max(1),
            max_snapshot_part: max_snapshot_part.max(1),
            max_change_part: max_change_part.max(1),
            now_ms: 0,
            next_session: 0,
            next_replica: 0,
            sessions: BTreeMap::new(),
            locks: BTreeMap::new(),
            presence: BTreeMap::new(),
            next_invite: 0,
            next_grant: 0,
            invites: BTreeMap::new(),
            grants: BTreeMap::new(),
            conversations: BTreeMap::new(),
            engine: RgaEngine,
            texts: BTreeMap::new(),
            text_log: Vec::new(),
            names: BTreeMap::new(),
            journal: VecDeque::new(),
            journal_bytes: 0,
            durable_version: 0,
            torn_tail: 0,
            counters: Counters::default(),
            store: None,
        }
    }

    /// Rebuild the document and the journal from what the log held. The stored snapshot is the
    /// compacted state at its own version, and the retained sets follow it one version at a time;
    /// a hole is refused rather than served, because a room that cannot prove its sequence would
    /// hand a joiner a tail with a gap.
    fn restore(&mut self, restored: Restored) -> Result<(), String> {
        let Restored { snapshot, entries, texts, names, torn_tail } = restored;
        if let Some((base, bytes)) = snapshot {
            let snapshot = Snapshot::decode(&bytes).ok_or_else(|| "the stored snapshot does not decode".to_owned())?;
            if snapshot.image.version != base {
                return Err(format!("the stored snapshot is at version {} but its record says {base}", snapshot.image.version));
            }
            self.replica.apply_snapshot(snapshot.clone()).map_err(|error| format!("the stored snapshot does not install: {error}"))?;
            self.base_replica.apply_snapshot(snapshot).map_err(|error| format!("the stored snapshot does not install: {error}"))?;
            self.base = base;
            self.head = base;
        }
        let mut expected = self.base.saturating_add(1);
        for (version, bytes) in entries {
            if version != expected {
                return Err(format!("the log holds version {version} where {expected} would follow"));
            }
            let change: ChangeSet =
                serde_json::from_slice(&bytes).map_err(|error| format!("the stored set at version {version} does not decode: {error}"))?;
            if change.version != version {
                return Err(format!("the stored set at version {version} names version {}", change.version));
            }
            self.replica.apply_remote(&change).map_err(|error| format!("the stored set at version {version} does not apply: {error}"))?;
            let bytes = bytes.len() as u64;
            self.journal.push_back(JournalEntry { version, change, bytes });
            self.journal_bytes = self.journal_bytes.saturating_add(bytes);
            self.head = version;
            expected = expected.saturating_add(1);
        }
        // A restored room's durable position is the last set the log held; the counter continues
        // from it. Torn bytes were never a version a client heard, so they are reported, not
        // replayed.
        self.durable_version = self.head;
        self.torn_tail = torn_tail;
        // Text records and finished names are independent of the version chain: replaying the
        // operations through the engine rebuilds the same strings, and a name is remembered at
        // the version its set took, so a retry that arrives after the restart is a no-op.
        for record in texts {
            let stored: StoredText = serde_json::from_slice(&record).map_err(|error| format!("a stored text record does not decode: {error}"))?;
            self.replay_text(&stored).map_err(|why| format!("a stored text record does not apply: {why}"))?;
            self.text_log.push(stored);
        }
        for (key, sequence) in names {
            self.remember_name(key, sequence);
        }
        Ok(())
    }

    /// Rebuild one text from a record: the creation makes the text exist, an operation merges into
    /// the engine state the records before it produced. An operation before its creation means the
    /// log cannot describe the room it came from, so the room refuses to open on it.
    fn replay_text(&mut self, record: &StoredText) -> Result<(), String> {
        let text = TextId::new(record.text().to_owned());
        match record.op() {
            None => {
                let empty = self.engine.empty();
                self.texts.entry(text).or_insert(empty);
            }
            Some(op) => {
                let current = self.texts.get(&text).cloned().ok_or_else(|| format!("`{text}` has an operation before its creation"))?;
                let next = self.engine.apply(&current, &op);
                self.texts.insert(text, next);
            }
        }
        Ok(())
    }

    /// Remember one finished submission at the version it landed on, bounded to the retry window:
    /// when the table is full the oldest version is the one whose retry window has passed.
    fn remember_name(&mut self, key: (String, String), sequence: u64) {
        self.names.insert(key, sequence);
        while self.names.len() > KEPT_NAMES {
            let Some(oldest) = self.names.iter().min_by_key(|(_, sequence)| **sequence).map(|(key, _)| key.clone()) else {
                break;
            };
            self.names.remove(&oldest);
        }
    }

    /// The version a finished submission under this session and name landed on, if the room still
    /// remembers it. The transport asks before it buffers a part, so a retry costs no assembly.
    fn landed_name(&self, sid: &str, name: &str) -> Option<u64> {
        self.names.get(&(sid.to_owned(), name.to_owned())).copied()
    }

    /// Whether the log still takes writes. A room whose log refused a record refuses every later
    /// write with its name rather than advancing a state a restart would not find.
    fn writable(&self) -> Result<(), String> {
        match &self.store {
            Some(durable) if durable.broken.is_some() => {
                let message = durable.broken.as_deref().unwrap_or("the journal is not writable");
                Err(format!("the journal is not writable ({message}); restart the room to recover the last stored version"))
            }
            _ => Ok(()),
        }
    }

    /// Append one text record before the state it produces is visible. A failed append poisons the
    /// room exactly as a failed set does: a restart would not replay a merge the host answered.
    fn append_text(&mut self, record: &StoredText) -> Result<(), String> {
        self.writable()?;
        let bytes = serde_json::to_vec(record).map_err(|error| error.to_string())?;
        if let Some(durable) = &mut self.store {
            if let Err(error) = durable.store.append_text(&bytes) {
                durable.broken = Some(error.to_string());
                return Err(format!("the text record was not stored: {error}"));
            }
            self.counters.appends = self.counters.appends.saturating_add(1);
        }
        self.text_log.push(record.clone());
        Ok(())
    }

    fn purge_locks(&mut self) {
        let now = self.now_ms;
        self.locks.retain(|_, held| held.expires_at_ms > now);
    }

    fn same_document(&self, document: &DocumentId) -> Result<(), SessionError> {
        if document == &self.document {
            Ok(())
        } else {
            Err(SessionError::Invalid(format!("this relay serves `{}`, not `{document}`", self.document)))
        }
    }

    /// The one conversation a document maps to. It is derived from the room key, so a reconnect
    /// finds the same record and a second relay for another document cannot collide with it.
    fn conversation(&self) -> ConversationId {
        ConversationId::new(format!("conversation:{}", self.document))
    }

    fn admitted(&self, session: &SessionId) -> Result<Admitted, SessionError> {
        self.sessions.get(session).cloned().ok_or(SessionError::UnknownSession)
    }

    /// The versions after `after` as relay frames. A client at or below the compaction point is
    /// handed the compaction snapshot first and then the journal after it; a client inside the
    /// journal just gets the journal. The snapshot is not a version: it carries the compaction
    /// version, and the entries after it keep their own, so compaction never renumbers a set.
    fn tail(&mut self, after: u64) -> Result<Vec<Entry>, SessionError> {
        if after > self.head {
            return Err(SessionError::SequenceAhead);
        }
        if after == self.head {
            return Ok(Vec::new());
        }
        let mut out = Vec::new();
        let mut from = after;
        if after < self.base {
            // One snapshot image serves a client below the compaction point, however many parts
            // it travels in: the counter moves once per image, not once per frame.
            self.counters.snapshots = self.counters.snapshots.saturating_add(1);
            let snapshot = Snapshot::new(self.base_replica.document().image());
            let bytes = snapshot.encode().map_err(|error| SessionError::Invalid(format!("the snapshot does not encode: {error}")))?;
            if bytes.len() <= self.max_snapshot_part {
                out.push(Entry { sequence: Sequence(self.base), body: Body::Frame(Frame::new(bytes)) });
            } else {
                // A snapshot above one frame is split into parts; each carries the compaction
                // version in its header, so the receiver assembles the same bytes at the same
                // version. Parts keep the base sequence, so they are not renumbered either.
                for part in crate::snapshot::split(&bytes, self.base, self.max_snapshot_part) {
                    out.push(Entry { sequence: Sequence(self.base), body: Body::Frame(Frame::new(part)) });
                }
            }
            from = self.base;
        }
        for entry in self.journal.iter().filter(|entry| entry.version > from) {
            let frame = frame_of(&entry.change)
                .ok_or_else(|| SessionError::Invalid(format!("the change set of version {} does not encode", entry.version)))?;
            let bytes = frame.bytes();
            if bytes.len() <= self.max_change_part {
                out.push(Entry { sequence: Sequence(entry.version), body: Body::Frame(frame) });
            } else {
                // A set that carries a whole document image is larger than one message: it
                // travels as parts that all keep its own version, so the peer assembles the same
                // bytes at the same position and the journal is untouched. A structural undo of
                // the ten-thousand-row workbook is 19 863 419 bytes against a 16 MiB frame.
                for part in crate::changes::split(bytes, entry.version, self.max_change_part) {
                    out.push(Entry { sequence: Sequence(entry.version), body: Body::Frame(Frame::new(part)) });
                }
            }
        }
        Ok(out)
    }

    fn held_locks(&self, session: &SessionId) -> Vec<Lock> {
        self.locks
            .iter()
            .filter(|(_, held)| held.session == *session)
            .map(|(scope, held)| Lock {
                scope: scope.clone(),
                session: session.clone(),
                expires_in_ms: held.expires_at_ms.saturating_sub(self.now_ms),
            })
            .collect()
    }
}

pub struct LiveRelay {
    state: Mutex<State>,
}

impl LiveRelay {
    pub fn new(document: DocumentId, max_journal: usize) -> Self {
        LiveRelay::with_snapshot_part(document, max_journal, crate::snapshot::MAX_PART_BYTES)
    }

    /// A relay whose snapshots split at `max_snapshot_part` bytes. The default is
    /// [`MAX_PART_BYTES`](crate::snapshot::MAX_PART_BYTES); a small part in a test exercises the
    /// split-and-assemble path without a multi-megabyte workbook.
    pub fn with_snapshot_part(document: DocumentId, max_journal: usize, max_snapshot_part: usize) -> Self {
        LiveRelay::with_part_sizes(document, max_journal, max_snapshot_part, crate::changes::MAX_PART_BYTES)
    }

    /// A relay whose snapshots and change sets split at their own part sizes. A small part in a
    /// test exercises the split-and-assemble paths without a multi-megabyte workbook.
    pub fn with_part_sizes(document: DocumentId, max_journal: usize, max_snapshot_part: usize, max_change_part: usize) -> Self {
        LiveRelay { state: Mutex::new(State::blank(document, max_journal, max_snapshot_part, max_change_part)) }
    }

    /// A room whose journal and counter live in the log at `path`, restored from what the last host
    /// stored (RFC-0020 guarantee 2: a sequenced operation is durable and the counter outlives the
    /// process). A missing or empty file is a fresh room; the file is created.
    pub fn open(path: impl AsRef<Path>, document: DocumentId, max_journal: usize) -> Result<LiveRelay, StoreError> {
        LiveRelay::open_with_part_sizes(path, document, max_journal, crate::snapshot::MAX_PART_BYTES, crate::changes::MAX_PART_BYTES)
    }

    /// [`LiveRelay::open`] with the transport's split sizes, so a test can carry a snapshot or a
    /// set in more than one frame and restart across it.
    pub fn open_with_part_sizes(
        path: impl AsRef<Path>,
        document: DocumentId,
        max_journal: usize,
        max_snapshot_part: usize,
        max_change_part: usize,
    ) -> Result<LiveRelay, StoreError> {
        let path = path.as_ref();
        let (store, restored) = Store::open(path, document.as_str())?;
        let mut state = State::blank(document, max_journal, max_snapshot_part, max_change_part);
        state.restore(restored).map_err(|why| StoreError::format(path, why))?;
        state.store = Some(Durable { store, broken: None });
        Ok(LiveRelay { state: Mutex::new(state) })
    }

    /// The ordered tail after `after`, served on an already-admitted session. This is the tail
    /// subscription: a client polls it with its own session id instead of minting and dropping a
    /// join every tick. A client below the compaction point receives the snapshot parts and the
    /// retained tail; the session's acknowledged version moves to the head afterwards, exactly as
    /// a resume does, so a later reconnect still asks only for what it has not seen.
    pub fn subscribe(&self, document: &DocumentId, session: &SessionId, after: u64) -> Result<(Sequence, Vec<Entry>), SessionError> {
        let mut state = self.lock();
        state.same_document(document)?;
        state.admitted(session)?;
        let tail = state.tail(after)?;
        let head = state.head;
        if let Some(record) = state.sessions.get_mut(session) {
            record.ack = head;
        }
        Ok((Sequence(head), tail))
    }

    /// Whether `session` was minted for the cabinet session `sid`.
    pub fn admits(&self, session: &SessionId, sid: &str) -> bool {
        self.lock().sessions.get(session).is_some_and(|admitted| admitted.sid == sid)
    }

    /// The role a session joined with, or `None` for an unknown session. The invite contract
    /// carries no session, so the transport uses this to enforce "only an editor mints".
    pub fn role_of(&self, session: &SessionId) -> Option<Role> {
        self.lock().sessions.get(session).map(|admitted| admitted.peer.role)
    }

    /// The display name a session joined with. The conversation contract carries an author but no
    /// session, so the transport derives the author here rather than trusting the wire.
    pub fn author_of(&self, session: &SessionId) -> Option<String> {
        self.lock().sessions.get(session).map(|admitted| admitted.peer.display.clone())
    }

    /// The version a finished chunked submission under this cabinet session and name landed on, if
    /// the room still remembers it. A retry — including one after a restart, when the client's old
    /// session is gone — is answered with this version instead of applying the set a second time.
    pub fn landed(&self, sid: &str, name: &str) -> Option<u64> {
        self.lock().landed_name(sid, name)
    }

    pub fn bind(&self, session: &SessionId, sid: &str) {
        if let Some(admitted) = self.lock().sessions.get_mut(session) {
            admitted.sid = sid.to_owned();
        }
    }

    /// Advance the relay's clock. Locks and invites compare their expiry against it, so a test
    /// can let a lock lapse or an invite expire without sleeping. The transport never moves it;
    /// a production clock is the host's concern.
    pub fn advance_ms(&self, ms: u64) {
        let mut state = self.lock();
        state.now_ms = state.now_ms.saturating_add(ms);
        state.purge_locks();
    }

    /// The room's health: the journal's position, the log behind it, the admitted sessions and
    /// the counters. One lock spans the read, so the numbers come from one consistent moment
    /// rather than a set of reads that could straddle a submission.
    pub fn health(&self) -> Health {
        let state = self.lock();
        let store = match &state.store {
            None => StoreHealth { state: StoreState::Memory, last_durable_version: 0, bytes: 0, torn_tail_bytes: state.torn_tail, reason: None },
            Some(durable) => StoreHealth {
                state: if durable.broken.is_some() { StoreState::Broken } else { StoreState::Ok },
                last_durable_version: state.durable_version,
                bytes: durable.store.len(),
                torn_tail_bytes: state.torn_tail,
                reason: durable.broken.clone(),
            },
        };
        Health {
            version: crate::health::VERSION,
            contract: crate::health::CONTRACT_VERSION,
            rooms: 1,
            clients: state.sessions.len(),
            texts: state.texts.len(),
            journal: JournalHealth { head: state.head, base: state.base, entries: state.journal.len(), bytes: state.journal_bytes },
            store,
            counters: state.counters,
        }
    }

    /// Record one call the transport answered with a named error. The transport calls it once per
    /// error reply, so `refusals` counts what a client actually saw refused and not every internal
    /// refusal of an offer an embedder caught.
    pub fn refused(&self) {
        let mut state = self.lock();
        state.counters.refusals = state.counters.refusals.saturating_add(1);
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Submit one change set, optionally under the client's name for it. A named retry — the same
    /// cabinet session and the same content-addressed name — answers the version the set already
    /// landed on and applies nothing, whether the first attempt happened before or after the last
    /// restart. The name is stored in the set's own record, so the flush that made the version
    /// durable is the one that made the retry recognisable.
    pub fn submit_named(&self, document: &DocumentId, session: &SessionId, body: Body, name: Option<&str>) -> Result<Sequence, SessionError> {
        let mut state = self.lock();
        state.same_document(document)?;
        let admitted = state.admitted(session)?;
        if admitted.peer.role != Role::Edit {
            return Err(SessionError::ReadOnly);
        }
        let sid = admitted.sid;
        let name = name.map(|name| (sid.clone(), name.to_owned()));
        if let Some(sequence) = name.as_ref().and_then(|key| state.landed_name(&key.0, &key.1)) {
            return Ok(Sequence(sequence));
        }
        let (scope, payload) = match &body {
            Body::Command { scope, payload } if scope.as_str() == gridcraft_collab_adapter::CHANGE_SCOPE => (scope.clone(), payload),
            Body::Command { .. } => return Err(SessionError::Invalid("the command is not in the change scope".to_owned())),
            Body::Crdt { .. } => return Err(SessionError::Invalid("this relay sequences change sets only; the text path is absent".to_owned())),
            Body::Frame(_) => return Err(SessionError::Invalid("a client submits commands, not relay frames".to_owned())),
        };
        let proposal: Proposal =
            serde_json::from_slice(payload).map_err(|error| SessionError::Invalid(format!("the change set does not decode: {error}")))?;
        state.purge_locks();
        match state.locks.get(&scope) {
            Some(held) if held.session == *session => {}
            Some(held) => return Err(SessionError::Locked { scope, holder: PeerId::new(held.session.as_str()) }),
            None => return Err(SessionError::LockRequired(scope)),
        }
        // A room whose log stopped taking writes refuses before it authors anything: the replica
        // must not run ahead of the last stored version, or a restart would replay to a position
        // the acknowledged sequence never reached.
        state.writable().map_err(SessionError::Invalid)?;
        // The relay is the document's version authority: the next ordered position is its own
        // counter, never the replica's guess, and the set is authored at exactly that version.
        let version = state.head.saturating_add(1);
        let recalc = proposal.recalc;
        let change = state.replica.author_at_with(session.as_str(), proposal.ops, version, recalc).map_err(|error| match error {
            EditError::Viewer => SessionError::ReadOnly,
            EditError::Apply(ApplyError::VersionGap { current, got }) => {
                SessionError::Invalid(format!("the relay's version {got} is not the replica's next position after {current}"))
            }
            other => SessionError::Invalid(other.to_string()),
        })?;
        // A sequenced set is durable before the caller hears its version: the record is flushed
        // first, so a restart replays exactly what was acknowledged and never a set it missed.
        let encoded = serde_json::to_vec(&change).map_err(|error| SessionError::Invalid(format!("version {version} does not encode: {error}")))?;
        if let Some(durable) = &mut state.store {
            let stored = match &name {
                Some((sid, name)) => durable.store.append_named(version, sid, name, &encoded),
                None => durable.store.append(version, &encoded),
            };
            if let Err(error) = stored {
                durable.broken = Some(error.to_string());
                return Err(SessionError::Invalid(format!("version {version} was not stored: {error}")));
            }
            state.counters.appends = state.counters.appends.saturating_add(1);
            state.durable_version = version;
        }
        if let Some(key) = name {
            state.remember_name(key, version);
        }
        let bytes = encoded.len() as u64;
        state.journal.push_back(JournalEntry { version, change, bytes });
        state.journal_bytes = state.journal_bytes.saturating_add(bytes);
        state.counters.completions = state.counters.completions.saturating_add(1);
        // Compact from the front: apply each evicted set to the base replica so the relay keeps a
        // snapshot of the compacted state, and advance the base to that set's version. The base
        // replica moves one set at a time, so a snapshot's document and its version agree.
        let mut compacted = false;
        while state.journal.len() > state.max_journal {
            let Some(evicted) = state.journal.pop_front() else {
                break;
            };
            state.journal_bytes = state.journal_bytes.saturating_sub(evicted.bytes);
            state
                .base_replica
                .apply_remote(&evicted.change)
                .map_err(|error| SessionError::Invalid(format!("the relay could not compact version {}: {error}", evicted.version)))?;
            state.base = evicted.version;
            compacted = true;
        }
        state.head = version;
        if compacted {
            state.counters.compactions = state.counters.compactions.saturating_add(1);
            // The stored snapshot stays paired with its version and the retained journal follows
            // it. A rewrite that fails leaves the previous log in place: every set after it was
            // appended and still replays, so the compaction is an optimisation, not a promise, and
            // the next compaction tries again.
            let snapshot = Snapshot::new(state.base_replica.document().image())
                .encode()
                .map_err(|error| SessionError::Invalid(format!("the compaction snapshot does not encode: {error}")))?;
            let entries = state
                .journal
                .iter()
                .map(|entry| Ok((entry.version, serde_json::to_vec(&entry.change).map_err(|error| SessionError::Invalid(error.to_string()))?)))
                .collect::<Result<Vec<_>, SessionError>>()?;
            // The text state and the finished names the contract does not version keep their own
            // records through the rewrite: a compaction must not lose a text or forget a retry.
            let texts = state
                .text_log
                .iter()
                .map(|record| serde_json::to_vec(record).map_err(|error| SessionError::Invalid(error.to_string())))
                .collect::<Result<Vec<_>, SessionError>>()?;
            let names: Vec<((String, String), u64)> = state.names.iter().map(|(key, sequence)| (key.clone(), *sequence)).collect();
            let base = state.base;
            if let Some(durable) = &mut state.store {
                let _ = durable.store.rewrite(Some((base, snapshot.as_slice())), &entries, &texts, &names);
            }
        }
        Ok(Sequence(version))
    }
}

impl Session for LiveRelay {
    fn join(&self, document: &DocumentId, request: &JoinRequest) -> Result<Joined, SessionError> {
        let mut state = self.lock();
        state.same_document(document)?;
        state.purge_locks();
        if let Join::Session(session) = &request.resume {
            let admitted = state.admitted(session)?;
            let tail = state.tail(admitted.ack)?;
            let locks = state.held_locks(session);
            let head = state.head;
            if let Some(record) = state.sessions.get_mut(session) {
                record.ack = head;
            }
            return Ok(Joined {
                session: session.clone(),
                peer: admitted.peer,
                relay: state.relay.clone(),
                sequence: Sequence(head),
                replica: admitted.replica,
                resumed: true,
                tail,
                locks,
            });
        }
        let after = match &request.resume {
            Join::New => 0,
            Join::After(sequence) => sequence.0,
            Join::Session(_) => state.head,
        };
        let tail = state.tail(after)?;
        let number = state.next_session;
        state.next_session = state.next_session.saturating_add(1);
        let replica = ReplicaId(state.next_replica);
        state.next_replica = state.next_replica.saturating_add(1);
        let session = SessionId::new(format!("session-{number}"));
        let peer = Peer { id: session.as_str().into(), display: request.display.clone(), role: request.role, at: None };
        let head = state.head;
        state.sessions.insert(session.clone(), Admitted { peer: peer.clone(), replica, ack: head, sid: String::new() });
        Ok(Joined { session, peer, relay: state.relay.clone(), sequence: Sequence(head), replica, resumed: false, tail, locks: Vec::new() })
    }

    fn acquire(&self, document: &DocumentId, session: &SessionId, scope: &Scope, ttl_ms: u64) -> Result<Lock, SessionError> {
        let mut state = self.lock();
        state.same_document(document)?;
        state.admitted(session)?;
        state.purge_locks();
        if let Some(held) = state.locks.get(scope)
            && held.session != *session
        {
            return Err(SessionError::Locked { scope: scope.clone(), holder: PeerId::new(held.session.as_str()) });
        }
        let expires_at_ms = state.now_ms.saturating_add(ttl_ms);
        state.locks.insert(scope.clone(), Held { session: session.clone(), expires_at_ms });
        Ok(Lock { scope: scope.clone(), session: session.clone(), expires_in_ms: ttl_ms })
    }

    fn refresh(&self, document: &DocumentId, session: &SessionId, scope: &Scope, ttl_ms: u64) -> Result<Lock, SessionError> {
        let mut state = self.lock();
        state.same_document(document)?;
        state.admitted(session)?;
        state.purge_locks();
        match state.locks.get(scope) {
            Some(held) if held.session == *session => {}
            Some(held) => return Err(SessionError::Locked { scope: scope.clone(), holder: PeerId::new(held.session.as_str()) }),
            None => return Err(SessionError::LockRequired(scope.clone())),
        }
        let expires_at_ms = state.now_ms.saturating_add(ttl_ms);
        state.locks.insert(scope.clone(), Held { session: session.clone(), expires_at_ms });
        Ok(Lock { scope: scope.clone(), session: session.clone(), expires_in_ms: ttl_ms })
    }

    fn release(&self, document: &DocumentId, session: &SessionId, scope: &Scope) -> Result<(), SessionError> {
        let mut state = self.lock();
        state.same_document(document)?;
        state.admitted(session)?;
        state.purge_locks();
        if let Some(held) = state.locks.get(scope)
            && held.session != *session
        {
            return Err(SessionError::Locked { scope: scope.clone(), holder: PeerId::new(held.session.as_str()) });
        }
        state.locks.remove(scope);
        Ok(())
    }

    fn submit(&self, document: &DocumentId, session: &SessionId, body: Body) -> Result<Sequence, SessionError> {
        self.submit_named(document, session, body, None)
    }

    fn leave(&self, document: &DocumentId, session: &SessionId) -> Result<(), SessionError> {
        let mut state = self.lock();
        state.same_document(document)?;
        state.admitted(session)?;
        state.sessions.remove(session);
        state.locks.retain(|_, held| held.session != *session);
        state.presence.retain(|(owner, _), _| owner != session);
        Ok(())
    }
}

impl Presence for LiveRelay {
    fn publish(&self, document: &DocumentId, session: &SessionId, kind: &str, payload: Vec<u8>) -> Result<(), PresenceError> {
        let mut state = self.lock();
        if document != &state.document {
            return Err(PresenceError::Absent);
        }
        if !state.sessions.contains_key(session) {
            return Err(PresenceError::UnknownSession);
        }
        state.presence.insert((session.clone(), kind.to_owned()), payload);
        Ok(())
    }

    fn snapshot(&self, document: &DocumentId) -> Result<Vec<PeerPresence>, PresenceError> {
        let state = self.lock();
        if document != &state.document {
            return Err(PresenceError::Absent);
        }
        let mut out = Vec::new();
        for ((session, kind), payload) in &state.presence {
            if let Some(admitted) = state.sessions.get(session) {
                out.push(PeerPresence { peer: admitted.peer.clone(), kind: kind.clone(), payload: payload.clone() });
            }
        }
        Ok(out)
    }

    fn leave(&self, document: &DocumentId, session: &SessionId) -> Result<(), PresenceError> {
        let mut state = self.lock();
        if document != &state.document {
            return Err(PresenceError::Absent);
        }
        state.presence.retain(|(owner, _), _| owner != session);
        Ok(())
    }
}

/// A one-time secret the caller cannot predict from the document or the counter. Two freshly
/// seeded `RandomState`s give 128 bits for the key; the invite is the only record of it, so a
/// leaked key cannot be re-derived by minting again. The format lives behind the contract.
fn minted_key(document: &DocumentId, number: u64) -> InviteKey {
    use std::hash::{BuildHasher, Hash, Hasher};

    let mut first = std::collections::hash_map::RandomState::new().build_hasher();
    document.hash(&mut first);
    number.hash(&mut first);
    let high = first.finish();
    let mut second = std::collections::hash_map::RandomState::new().build_hasher();
    high.hash(&mut second);
    number.hash(&mut second);
    InviteKey::new(format!("{high:016x}{:016x}", second.finish()))
}

impl Invites for LiveRelay {
    fn mint(&self, document: &DocumentId, access: Access, expires_at_ms: Option<u64>) -> Result<(Invite, InviteKey), InviteError> {
        let mut state = self.lock();
        if document != &state.document {
            return Err(InviteError::Absent);
        }
        let number = state.next_invite;
        state.next_invite = state.next_invite.saturating_add(1);
        let invite = Invite { id: InviteId::new(format!("invite-{number}")), document: document.clone(), access, expires_at_ms };
        let key = minted_key(document, number);
        state.invites.insert(
            invite.id.clone(),
            InviteRecord { invite: invite.clone(), key: key.as_str().to_owned(), redeemed_by: None, grant: None, revoked: false },
        );
        Ok((invite, key))
    }

    fn arrive(&self, key: &InviteKey) -> Result<Preview, InviteError> {
        let state = self.lock();
        let record = state.invites.values().find(|record| record.key == key.as_str()).ok_or(InviteError::Unknown)?;
        let expired = record.invite.expires_at_ms.is_some_and(|at| state.now_ms >= at);
        Ok(Preview {
            document: record.invite.document.clone(),
            access: record.invite.access,
            expires_at_ms: record.invite.expires_at_ms,
            redeemable: !record.revoked && !expired && record.redeemed_by.is_none(),
        })
    }

    fn open(&self, key: &InviteKey, redeemer: &str) -> Result<OpenOutcome, InviteError> {
        let mut state = self.lock();
        let now = state.now_ms;
        let id =
            state.invites.values().find(|record| record.key == key.as_str()).map(|record| record.invite.id.clone()).ok_or(InviteError::Unknown)?;
        // A redemption outlives the key: a retry by the same redeemer replays the grant even after
        // the invite was revoked or expired, and a second redeemer is refused.
        let record = state.invites.get(&id).ok_or(InviteError::Unknown)?;
        if let Some(existing) = &record.redeemed_by {
            if existing != redeemer {
                return Err(InviteError::AlreadyRedeemed);
            }
            let grant = record.grant.as_ref().ok_or(InviteError::Unknown)?;
            return Ok(OpenOutcome::Replayed(state.grants.get(grant).ok_or(InviteError::Revoked)?.clone()));
        }
        if record.revoked {
            return Err(InviteError::Revoked);
        }
        if record.invite.expires_at_ms.is_some_and(|at| now >= at) {
            return Err(InviteError::Expired);
        }
        let grant = Grant {
            id: GrantId::new(format!("grant-{}", state.next_grant)),
            invite: id.clone(),
            document: record.invite.document.clone(),
            access: record.invite.access,
            redeemer: redeemer.to_owned(),
        };
        state.next_grant = state.next_grant.saturating_add(1);
        let grant_id = grant.id.clone();
        let record = state.invites.get_mut(&id).ok_or(InviteError::Unknown)?;
        record.redeemed_by = Some(redeemer.to_owned());
        record.grant = Some(grant_id.clone());
        state.grants.insert(grant_id, grant.clone());
        Ok(OpenOutcome::Granted(grant))
    }

    /// Kill an unredeemed key. A grant already issued survives: ending it is `revoke_grant`.
    fn revoke(&self, invite: &InviteId) -> Result<(), InviteError> {
        let mut state = self.lock();
        state.invites.get_mut(invite).ok_or(InviteError::UnknownInviteOrGrant)?.revoked = true;
        Ok(())
    }

    fn revoke_grant(&self, grant: &GrantId) -> Result<(), InviteError> {
        let mut state = self.lock();
        state.grants.remove(grant).ok_or(InviteError::UnknownInviteOrGrant)?;
        Ok(())
    }
}

impl Conversations for LiveRelay {
    fn conversation_for(&self, document: &DocumentId) -> Result<Option<ConversationId>, ConversationError> {
        let state = self.lock();
        if document != &state.document {
            return Err(ConversationError::Absent);
        }
        Ok(Some(state.conversation()))
    }

    fn read(&self, conversation: &ConversationId, since: Option<u64>) -> Result<Vec<Message>, ConversationError> {
        let state = self.lock();
        if conversation != &state.conversation() {
            return Err(ConversationError::Unknown);
        }
        let Some(record) = state.conversations.get(conversation) else {
            return Ok(Vec::new());
        };
        let after = since.unwrap_or(0);
        Ok(record.messages.iter().filter(|message| message.id > after).cloned().collect())
    }

    /// Append a message at the relay's clock. The transport checks the session role; the contract
    /// itself carries none, so an empty or oversized body is the only refusal here.
    fn post(&self, conversation: &ConversationId, author: &str, body: &str) -> Result<Message, ConversationError> {
        if author.trim().is_empty() {
            return Err(ConversationError::Refused);
        }
        if body.trim().is_empty() || body.len() > MAX_MESSAGE_BYTES {
            return Err(ConversationError::Refused);
        }
        let mut state = self.lock();
        if conversation != &state.conversation() {
            return Err(ConversationError::Unknown);
        }
        let now = state.now_ms;
        let record = state.conversations.entry(conversation.clone()).or_default();
        let message = Message { id: record.next, author: author.to_owned(), body: body.to_owned(), at_ms: now };
        record.next = record.next.saturating_add(1);
        record.messages.push(message.clone());
        Ok(message)
    }
}

/// The lock-free text surface. A text is created before it is used, and an operation merges with
/// the engine's own rule, so the relay stores no order and moves no version. The contract carries
/// no session: the transport checks the role and admits the connection, exactly as it does for a
/// change set. Each creation and each merged operation is one durable record, written before the
/// state it produces is visible, so a room reopened on its log reads the same strings back at the
/// same version.
impl Texts for LiveRelay {
    fn create(&self, document: &DocumentId, text: &TextId) -> Result<TextState, TextError> {
        let mut state = self.lock();
        if document != &state.document {
            return Err(TextError::Unknown);
        }
        if let Some(existing) = state.texts.get(text) {
            return Ok(existing.clone());
        }
        let record = StoredText::Create { text: text.as_str().to_owned() };
        state.append_text(&record).map_err(|_| TextError::Invalid)?;
        let empty = state.engine.empty();
        state.texts.insert(text.clone(), empty.clone());
        Ok(empty)
    }

    fn apply(&self, document: &DocumentId, text: &TextId, op: &TextOp) -> Result<TextState, TextError> {
        let mut state = self.lock();
        if document != &state.document {
            return Err(TextError::Unknown);
        }
        let current = state.texts.get(text).cloned().ok_or(TextError::Unknown)?;
        let record = StoredText::from_op(text.as_str(), op);
        state.append_text(&record).map_err(|_| TextError::Invalid)?;
        let next = state.engine.apply(&current, op);
        state.texts.insert(text.clone(), next.clone());
        Ok(next)
    }

    fn state(&self, document: &DocumentId, text: &TextId) -> Result<TextState, TextError> {
        let state = self.lock();
        if document != &state.document {
            return Err(TextError::Unknown);
        }
        state.texts.get(text).cloned().ok_or(TextError::Unknown)
    }

    fn text(&self, document: &DocumentId, text: &TextId) -> Result<String, TextError> {
        let state = self.lock();
        if document != &state.document {
            return Err(TextError::Unknown);
        }
        let held = state.texts.get(text).ok_or(TextError::Unknown)?;
        Ok(state.engine.text(held))
    }
}

/// The largest message one post may carry. The relay bounds work so a client cannot make the
/// room's state grow without limit through the chat surface.
const MAX_MESSAGE_BYTES: usize = 8 * 1024;
