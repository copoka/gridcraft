//! The contract over one authoritative replica: sessions, locks, ordered change sets and
//! ephemeral presence. The relay owns the order; the adapter owns the document.

use std::collections::{BTreeMap, VecDeque};
use std::sync::{Mutex, MutexGuard};

use craft_live::{
    Body, DocumentId, Entry, Join, JoinRequest, Joined, Lock, Peer, PeerId, PeerPresence, Presence, PresenceError, RelayId, ReplicaId, Scope,
    Sequence, Session, SessionError, SessionId,
};
use gridcraft_collab_adapter::{ChangeSet, EditError, Proposal, Replica, Role};

use crate::frame_of;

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

struct JournalEntry {
    version: u64,
    change: ChangeSet,
}

struct State {
    document: DocumentId,
    relay: RelayId,
    replica: Replica,
    head: u64,
    max_journal: usize,
    now_ms: u64,
    next_session: u64,
    next_replica: u64,
    sessions: BTreeMap<SessionId, Admitted>,
    locks: BTreeMap<Scope, Held>,
    presence: BTreeMap<(SessionId, String), Vec<u8>>,
    journal: VecDeque<JournalEntry>,
}

impl State {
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

    fn admitted(&self, session: &SessionId) -> Result<Admitted, SessionError> {
        self.sessions.get(session).cloned().ok_or(SessionError::UnknownSession)
    }

    /// The versions after `after` as relay frames; a version below the journal's base needs a
    /// snapshot, which this increment does not carry.
    fn tail(&self, after: u64) -> Result<Vec<Entry>, SessionError> {
        if after > self.head {
            return Err(SessionError::SequenceAhead);
        }
        if after == self.head {
            return Ok(Vec::new());
        }
        let base = self.journal.front().map_or(self.head.saturating_add(1), |entry| entry.version.saturating_sub(1));
        if after < base {
            return Err(SessionError::Invalid(format!("this relay's journal starts after version {after} (at {base}); take a snapshot instead")));
        }
        self.journal
            .iter()
            .filter(|entry| entry.version > after)
            .map(|entry| {
                let frame = frame_of(&entry.change)
                    .ok_or_else(|| SessionError::Invalid(format!("the change set of version {} does not encode", entry.version)))?;
                Ok(Entry { sequence: Sequence(entry.version), body: Body::Frame(frame) })
            })
            .collect()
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
        let relay = RelayId::new(format!("relay:{document}"));
        LiveRelay {
            state: Mutex::new(State {
                document,
                relay,
                replica: Replica::blank("relay", Role::Edit),
                head: 0,
                max_journal: max_journal.max(1),
                now_ms: 0,
                next_session: 0,
                next_replica: 0,
                sessions: BTreeMap::new(),
                locks: BTreeMap::new(),
                presence: BTreeMap::new(),
                journal: VecDeque::new(),
            }),
        }
    }

    /// Whether `session` was minted for the cabinet session `sid`.
    pub fn admits(&self, session: &SessionId, sid: &str) -> bool {
        self.lock().sessions.get(session).is_some_and(|admitted| admitted.sid == sid)
    }

    pub fn bind(&self, session: &SessionId, sid: &str) {
        if let Some(admitted) = self.lock().sessions.get_mut(session) {
            admitted.sid = sid.to_owned();
        }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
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
        let mut state = self.lock();
        state.same_document(document)?;
        let admitted = state.admitted(session)?;
        if admitted.peer.role != Role::Edit {
            return Err(SessionError::ReadOnly);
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
        let change = state.replica.author_as(session.as_str(), proposal.ops).map_err(|error| match error {
            EditError::Viewer => SessionError::ReadOnly,
            other => SessionError::Invalid(other.to_string()),
        })?;
        let version = change.version;
        state.journal.push_back(JournalEntry { version, change });
        while state.journal.len() > state.max_journal {
            state.journal.pop_front();
        }
        state.head = version;
        Ok(Sequence(version))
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
