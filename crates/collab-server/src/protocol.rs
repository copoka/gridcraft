//! One JSON request, one JSON reply, naming the contract calls. Bytes are base64 so change sets
//! stay compact text; a relay tail is a `Body::Frame`, a submission a `Body::Command`.

use base64::{Engine as _, engine::general_purpose::STANDARD};
use craft_live::{
    Body, DocumentId, Entry, Frame, Join, JoinRequest, Joined, Lock, Peer, PeerPresence, PresenceError, Role, Scope, Sequence, SessionError,
    SessionId,
};
use serde::{Deserialize, Serialize};

pub(crate) const PROTOCOL: &str = "gridcraft-live/1";

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct Request {
    pub id: u64,
    pub call: Call,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub(crate) enum Call {
    Join { document: String, display: String, role: String, resume: Resume },
    Acquire { document: String, session: String, scope: String, ttl_ms: u64 },
    Refresh { document: String, session: String, scope: String, ttl_ms: u64 },
    Release { document: String, session: String, scope: String },
    Submit { document: String, session: String, body: BodyDto },
    Leave { document: String, session: String },
    Publish { document: String, session: String, kind: String, payload: String },
    Snapshot { document: String },
    PresenceLeave { document: String, session: String },
    Subscribe { document: String, session: String, after: u64 },
}

impl Call {
    pub(crate) fn document(&self) -> &str {
        match self {
            Call::Join { document, .. }
            | Call::Acquire { document, .. }
            | Call::Refresh { document, .. }
            | Call::Release { document, .. }
            | Call::Submit { document, .. }
            | Call::Leave { document, .. }
            | Call::Publish { document, .. }
            | Call::Snapshot { document }
            | Call::PresenceLeave { document, .. }
            | Call::Subscribe { document, .. } => document,
        }
    }

    pub(crate) fn session(&self) -> Option<&str> {
        match self {
            Call::Acquire { session, .. }
            | Call::Refresh { session, .. }
            | Call::Release { session, .. }
            | Call::Submit { session, .. }
            | Call::Leave { session, .. }
            | Call::Publish { session, .. }
            | Call::PresenceLeave { session, .. }
            | Call::Subscribe { session, .. } => Some(session),
            Call::Join { .. } | Call::Snapshot { .. } => None,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub(crate) enum Resume {
    New,
    After { sequence: u64 },
    Session { session: String },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "body", rename_all = "snake_case")]
pub(crate) enum BodyDto {
    Command { scope: String, payload: String },
    Crdt { kind: String, payload: String },
    Frame { payload: String },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct EntryDto {
    pub sequence: u64,
    pub body: BodyDto,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct PeerDto {
    pub id: String,
    pub display: String,
    pub role: String,
    pub at: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct LockDto {
    pub scope: String,
    pub session: String,
    pub expires_in_ms: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct PresenceDto {
    pub peer: PeerDto,
    pub kind: String,
    pub payload: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub(crate) enum Response {
    Ok { id: u64, reply: Reply },
    Error { id: u64, kind: String, message: String },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "result", rename_all = "snake_case")]
pub(crate) enum Reply {
    Joined {
        session: String,
        peer: PeerDto,
        relay: String,
        sequence: u64,
        replica: u64,
        resumed: bool,
        tail: Vec<EntryDto>,
        locks: Vec<LockDto>,
        protocol: String,
    },
    Lock {
        scope: String,
        session: String,
        expires_in_ms: u64,
    },
    Sequence {
        sequence: u64,
    },
    Done,
    Presence {
        peers: Vec<PresenceDto>,
    },
    /// The ordered tail after a subscription's version, without minting a session. A client below
    /// the compaction point receives the snapshot as [`Reply::SnapshotPart`] messages first.
    Tail {
        sequence: u64,
        entries: Vec<EntryDto>,
    },
    /// One part of a compaction snapshot. `payload` is base64 of the part's snapshot slice; the
    /// receiver joins the slices in `index` order and checks they are one `version` and `total`.
    SnapshotPart {
        sequence: u64,
        version: u64,
        index: u32,
        total: u32,
        payload: String,
    },
}

pub(crate) fn encode(bytes: &[u8]) -> String {
    STANDARD.encode(bytes)
}

pub(crate) fn decode(text: &str) -> Result<Vec<u8>, String> {
    STANDARD.decode(text).map_err(|_| "a byte payload is base64".to_owned())
}

pub(crate) fn role_out(role: Role) -> &'static str {
    match role {
        Role::Edit => "edit",
        Role::Comment => "comment",
        Role::View => "view",
    }
}

pub(crate) fn role_in(role: &str) -> Result<Role, String> {
    match role {
        "edit" => Ok(Role::Edit),
        "comment" => Ok(Role::Comment),
        "view" => Ok(Role::View),
        _ => Err(format!("unknown role `{role}`")),
    }
}

pub(crate) fn peer_out(peer: &Peer) -> PeerDto {
    PeerDto { id: peer.id.as_str().to_owned(), display: peer.display.clone(), role: role_out(peer.role).to_owned(), at: peer.at.clone() }
}

pub(crate) fn peer_in(peer: &PeerDto) -> Result<Peer, String> {
    Ok(Peer { id: peer.id.as_str().into(), display: peer.display.clone(), role: role_in(&peer.role)?, at: peer.at.clone() })
}

pub(crate) fn body_out(body: &Body) -> BodyDto {
    match body {
        Body::Command { scope, payload } => BodyDto::Command { scope: scope.as_str().to_owned(), payload: encode(payload) },
        Body::Crdt { kind, payload } => BodyDto::Crdt { kind: kind.clone(), payload: encode(payload) },
        Body::Frame(frame) => BodyDto::Frame { payload: encode(frame.bytes()) },
    }
}

pub(crate) fn body_in(body: &BodyDto) -> Result<Body, String> {
    Ok(match body {
        BodyDto::Command { scope, payload } => Body::Command { scope: Scope::new(scope.clone()), payload: decode(payload)? },
        BodyDto::Crdt { kind, payload } => Body::Crdt { kind: kind.clone(), payload: decode(payload)? },
        BodyDto::Frame { payload } => Body::Frame(Frame::new(decode(payload)?)),
    })
}

pub(crate) fn entry_out(entry: &Entry) -> EntryDto {
    EntryDto { sequence: entry.sequence.0, body: body_out(&entry.body) }
}

pub(crate) fn entry_in(entry: &EntryDto) -> Result<Entry, String> {
    Ok(Entry { sequence: Sequence(entry.sequence), body: body_in(&entry.body)? })
}

pub(crate) fn lock_out(lock: &Lock) -> LockDto {
    LockDto { scope: lock.scope.as_str().to_owned(), session: lock.session.as_str().to_owned(), expires_in_ms: lock.expires_in_ms }
}

pub(crate) fn joined_out(joined: &Joined) -> Reply {
    Reply::Joined {
        session: joined.session.as_str().to_owned(),
        peer: peer_out(&joined.peer),
        relay: joined.relay.as_str().to_owned(),
        sequence: joined.sequence.0,
        replica: joined.replica.0,
        resumed: joined.resumed,
        tail: joined.tail.iter().map(entry_out).collect(),
        locks: joined.locks.iter().map(lock_out).collect(),
        protocol: PROTOCOL.to_owned(),
    }
}

pub(crate) fn joined_in(reply: &Reply) -> Result<Joined, String> {
    let Reply::Joined { session, peer, relay, sequence, replica, resumed, tail, locks, protocol } = reply else {
        return Err("the relay did not answer a join".to_owned());
    };
    if protocol != PROTOCOL {
        return Err(format!("the relay speaks {protocol}, not {PROTOCOL}"));
    }
    let tail = tail.iter().map(entry_in).collect::<Result<Vec<_>, _>>()?;
    let locks = locks
        .iter()
        .map(|lock| {
            Ok(Lock { scope: Scope::new(lock.scope.clone()), session: SessionId::new(lock.session.clone()), expires_in_ms: lock.expires_in_ms })
        })
        .collect::<Result<Vec<_>, String>>()?;
    Ok(Joined {
        session: SessionId::new(session.clone()),
        peer: peer_in(peer)?,
        relay: relay.as_str().into(),
        sequence: Sequence(*sequence),
        replica: (*replica).into(),
        resumed: *resumed,
        tail,
        locks,
    })
}

pub(crate) fn presence_out(value: &PeerPresence) -> PresenceDto {
    PresenceDto { peer: peer_out(&value.peer), kind: value.kind.clone(), payload: encode(&value.payload) }
}

pub(crate) fn presence_in(value: &PresenceDto) -> Result<PeerPresence, String> {
    Ok(PeerPresence { peer: peer_in(&value.peer)?, kind: value.kind.clone(), payload: decode(&value.payload)? })
}

pub(crate) fn join_in(call: &Call) -> Result<(DocumentId, JoinRequest), String> {
    let Call::Join { document, display, role, resume } = call else {
        return Err("not a join".to_owned());
    };
    let resume = match resume {
        Resume::New => Join::New,
        Resume::After { sequence } => Join::After(Sequence(*sequence)),
        Resume::Session { session } => Join::Session(SessionId::new(session.clone())),
    };
    Ok((DocumentId::new(document.clone()), JoinRequest { display: display.clone(), role: role_in(role)?, resume }))
}

pub(crate) fn error_kind(error: &SessionError) -> &'static str {
    match error {
        SessionError::Absent => "absent",
        SessionError::UnknownSession => "unknown_session",
        SessionError::SequenceAhead => "sequence_ahead",
        SessionError::Locked { .. } => "locked",
        SessionError::LockRequired(_) => "lock_required",
        SessionError::ReadOnly => "read_only",
        SessionError::Invalid(_) => "invalid",
    }
}

pub(crate) fn presence_kind(error: &PresenceError) -> &'static str {
    match error {
        PresenceError::Absent => "absent",
        PresenceError::UnknownSession => "unknown_session",
    }
}
