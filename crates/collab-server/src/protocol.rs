//! One JSON request, one JSON reply, naming the contract calls. Bytes are base64 so change sets
//! stay compact text; a relay tail is a `Body::Frame`, a submission a `Body::Command`.

use base64::{Engine as _, engine::general_purpose::STANDARD};
use craft_live::{
    Access, Body, ConversationError, DocumentId, ElementId, Entry, Frame, Grant, GrantId, Invite, InviteError, InviteId, Join, JoinRequest, Joined,
    Lock, Message, Peer, PeerPresence, PresenceError, Preview, ReplicaId, Role, Scope, Sequence, SessionError, SessionId, TextError, TextOp,
};
use serde::{Deserialize, Serialize};

pub(crate) const PROTOCOL: &str = "gridcraft-live/2";

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct Request {
    pub id: u64,
    pub call: Call,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub(crate) enum Call {
    Join {
        document: String,
        display: String,
        role: String,
        resume: Resume,
    },
    Acquire {
        document: String,
        session: String,
        scope: String,
        ttl_ms: u64,
    },
    Refresh {
        document: String,
        session: String,
        scope: String,
        ttl_ms: u64,
    },
    Release {
        document: String,
        session: String,
        scope: String,
    },
    Submit {
        document: String,
        session: String,
        body: BodyDto,
    },
    /// One part of a change set above one transport message. `change` names the submission, so
    /// parts may arrive in any order and repeat; `total` is fixed by the first part. The reply
    /// names the ordered version once the last part lands and the relay applies the whole set.
    SubmitPart {
        document: String,
        session: String,
        change: String,
        index: u32,
        total: u32,
        payload: String,
    },
    Leave {
        document: String,
        session: String,
    },
    Publish {
        document: String,
        session: String,
        kind: String,
        payload: String,
    },
    Snapshot {
        document: String,
    },
    PresenceLeave {
        document: String,
        session: String,
    },
    Subscribe {
        document: String,
        session: String,
        after: u64,
    },
    /// Mint a one-time invite. The session must be an editor's; the relay can only check the
    /// role, so "who may share" is decided here, on the transport.
    Mint {
        document: String,
        session: String,
        access: String,
        expires_at_ms: Option<u64>,
    },
    /// Preview an invite link. Carries no session: a guest reaches it with the key alone.
    Arrive {
        key: String,
    },
    /// Redeem a one-time key. A guest needs no account here; the redeemer name is the display
    /// name the grant records.
    Open {
        key: String,
        redeemer: String,
    },
    Revoke {
        document: String,
        session: String,
        invite: String,
    },
    RevokeGrant {
        document: String,
        session: String,
        grant: String,
    },
    /// The conversation this document maps to. A backend with no chat answers `None`, so the
    /// host draws no conversation surface at all.
    Conversation {
        document: String,
        session: String,
    },
    /// Messages after `since`, in order. `None` reads the whole record; an id is the cursor a
    /// client holds, so a reconnect replays only what it has not seen.
    ReadConversation {
        document: String,
        session: String,
        conversation: String,
        since: Option<u64>,
    },
    /// Append a message. The author is the session's display name, never the wire; the transport
    /// refuses a viewer or commenter before the relay sees it.
    Post {
        document: String,
        session: String,
        conversation: String,
        body: String,
    },
    /// Create a text before the first operation. Only an editor may create or edit text.
    CreateText {
        document: String,
        session: String,
        text: String,
    },
    /// Merge one lock-free character operation. The op carries the causal element id, so order
    /// and repeats do not matter; the reply is the resolved text.
    ApplyText {
        document: String,
        session: String,
        text: String,
        operation: TextOpDto,
    },
    /// Read a text's resolved string. A text that was never created is `unknown`.
    ReadText {
        document: String,
        session: String,
        text: String,
    },
}

impl Call {
    pub(crate) fn document(&self) -> Option<&str> {
        match self {
            Call::Join { document, .. }
            | Call::Acquire { document, .. }
            | Call::Refresh { document, .. }
            | Call::Release { document, .. }
            | Call::Submit { document, .. }
            | Call::SubmitPart { document, .. }
            | Call::Leave { document, .. }
            | Call::Publish { document, .. }
            | Call::Snapshot { document }
            | Call::PresenceLeave { document, .. }
            | Call::Subscribe { document, .. }
            | Call::Mint { document, .. }
            | Call::Revoke { document, .. }
            | Call::RevokeGrant { document, .. }
            | Call::Conversation { document, .. }
            | Call::ReadConversation { document, .. }
            | Call::Post { document, .. }
            | Call::CreateText { document, .. }
            | Call::ApplyText { document, .. }
            | Call::ReadText { document, .. } => Some(document),
            Call::Arrive { .. } | Call::Open { .. } => None,
        }
    }

    pub(crate) fn session(&self) -> Option<&str> {
        match self {
            Call::Acquire { session, .. }
            | Call::Refresh { session, .. }
            | Call::Release { session, .. }
            | Call::Submit { session, .. }
            | Call::SubmitPart { session, .. }
            | Call::Leave { session, .. }
            | Call::Publish { session, .. }
            | Call::PresenceLeave { session, .. }
            | Call::Subscribe { session, .. }
            | Call::Mint { session, .. }
            | Call::Revoke { session, .. }
            | Call::RevokeGrant { session, .. }
            | Call::Conversation { session, .. }
            | Call::ReadConversation { session, .. }
            | Call::Post { session, .. }
            | Call::CreateText { session, .. }
            | Call::ApplyText { session, .. }
            | Call::ReadText { session, .. } => Some(session),
            Call::Join { .. } | Call::Snapshot { .. } | Call::Arrive { .. } | Call::Open { .. } => None,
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

/// One character position on the wire. The element id is the causal name the engine merges by,
/// never a byte offset.
#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub(crate) struct ElementDto {
    pub replica: u64,
    pub counter: u64,
}

/// One `craft_live::TextOp` on the wire. An insert carries one scalar; a multi-character edit is a
/// run of these, so the engine's causal merge applies unchanged.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub(crate) enum TextOpDto {
    Insert { id: ElementDto, after: Option<ElementDto>, text: String },
    Delete { id: ElementDto },
}

impl TextOpDto {
    pub(crate) fn of(op: &TextOp) -> TextOpDto {
        match *op {
            TextOp::Insert { id, after, text } => TextOpDto::Insert { id: element_out(id), after: after.map(element_out), text: text.to_string() },
            TextOp::Delete { id } => TextOpDto::Delete { id: element_out(id) },
        }
    }

    pub(crate) fn to_op(&self) -> Result<TextOp, String> {
        match self {
            TextOpDto::Insert { id, after, text } => {
                let mut scalars = text.chars();
                let scalar = scalars.next().ok_or_else(|| "an inserted text is one scalar".to_owned())?;
                if scalars.next().is_some() {
                    return Err("an inserted text is one scalar".to_owned());
                }
                Ok(TextOp::Insert { id: element_in(*id), after: after.map(element_in), text: scalar })
            }
            TextOpDto::Delete { id } => Ok(TextOp::Delete { id: element_in(*id) }),
        }
    }
}

fn element_out(id: ElementId) -> ElementDto {
    ElementDto { replica: id.replica.0, counter: id.counter }
}

fn element_in(dto: ElementDto) -> ElementId {
    ElementId { replica: ReplicaId(dto.replica), counter: dto.counter }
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
pub(crate) struct InviteDto {
    pub id: String,
    pub document: String,
    pub access: String,
    pub expires_at_ms: Option<u64>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct PreviewDto {
    pub document: String,
    pub access: String,
    pub expires_at_ms: Option<u64>,
    pub redeemable: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct GrantDto {
    pub id: String,
    pub invite: String,
    pub document: String,
    pub access: String,
    pub redeemer: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct MessageDto {
    pub id: u64,
    pub author: String,
    pub body: String,
    pub at_ms: u64,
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
    /// One part of a change set above one message. The peer joins the slices by `sequence` and
    /// index and refuses an incomplete run instead of applying a truncated image; every part of
    /// one set keeps the set's own `version`, so joining them never moves a version.
    EntryPart {
        sequence: u64,
        version: u64,
        index: u32,
        total: u32,
        payload: String,
    },
    /// A change-set part the relay holds. `sequence` is filled on the part that completed the set
    /// and carried it to the journal; every earlier part answers `None` and moves no version.
    Part {
        change: String,
        index: u32,
        total: u32,
        sequence: Option<u64>,
    },
    /// A minted invite and its one-time key. The key is the only secret and it never appears in
    /// an error or a log.
    Minted {
        invite: InviteDto,
        key: String,
    },
    /// What an invite link shows before anyone redeems it.
    Previewed {
        preview: PreviewDto,
    },
    /// The result of a redemption. `replayed` marks a same-redeemer retry that returns the same
    /// grant instead of issuing a second one.
    Opened {
        replayed: bool,
        grant: GrantDto,
    },
    /// The conversation this room maps to, or `None` when the backend has none.
    Conversation {
        conversation: Option<String>,
    },
    /// Messages after the client's cursor, in order.
    Messages {
        messages: Vec<MessageDto>,
    },
    /// The message the relay appended, with its assigned id and the relay's clock.
    Posted {
        message: MessageDto,
    },
    /// A text's resolved string after a create/apply/read. The opaque `TextState` never crosses
    /// the wire: the engine merges the operations, and only the reading is shared.
    Text {
        text: String,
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

pub(crate) fn access_out(access: Access) -> &'static str {
    match access {
        Access::Edit => "edit",
        Access::Comment => "comment",
        Access::View => "view",
    }
}

pub(crate) fn access_in(access: &str) -> Result<Access, String> {
    match access {
        "edit" => Ok(Access::Edit),
        "comment" => Ok(Access::Comment),
        "view" => Ok(Access::View),
        _ => Err(format!("unknown access `{access}`")),
    }
}

/// The role a guest joins with when it presents an invite: the invite's access is the ceiling.
pub(crate) fn access_role(access: Access) -> Role {
    match access {
        Access::Edit => Role::Edit,
        Access::Comment => Role::Comment,
        Access::View => Role::View,
    }
}

pub(crate) fn invite_out(invite: &Invite) -> InviteDto {
    InviteDto {
        id: invite.id.as_str().to_owned(),
        document: invite.document.as_str().to_owned(),
        access: access_out(invite.access).to_owned(),
        expires_at_ms: invite.expires_at_ms,
    }
}

pub(crate) fn invite_in(invite: &InviteDto) -> Result<Invite, InviteError> {
    Ok(Invite {
        id: InviteId::new(invite.id.clone()),
        document: DocumentId::new(invite.document.clone()),
        access: access_in(&invite.access).map_err(|_| InviteError::Unknown)?,
        expires_at_ms: invite.expires_at_ms,
    })
}

pub(crate) fn preview_out(preview: &Preview) -> PreviewDto {
    PreviewDto {
        document: preview.document.as_str().to_owned(),
        access: access_out(preview.access).to_owned(),
        expires_at_ms: preview.expires_at_ms,
        redeemable: preview.redeemable,
    }
}

pub(crate) fn preview_in(preview: &PreviewDto) -> Result<Preview, InviteError> {
    Ok(Preview {
        document: DocumentId::new(preview.document.clone()),
        access: access_in(&preview.access).map_err(|_| InviteError::Unknown)?,
        expires_at_ms: preview.expires_at_ms,
        redeemable: preview.redeemable,
    })
}

pub(crate) fn grant_out(grant: &Grant) -> GrantDto {
    GrantDto {
        id: grant.id.as_str().to_owned(),
        invite: grant.invite.as_str().to_owned(),
        document: grant.document.as_str().to_owned(),
        access: access_out(grant.access).to_owned(),
        redeemer: grant.redeemer.clone(),
    }
}

pub(crate) fn grant_in(grant: &GrantDto) -> Result<Grant, InviteError> {
    Ok(Grant {
        id: GrantId::new(grant.id.clone()),
        invite: InviteId::new(grant.invite.clone()),
        document: DocumentId::new(grant.document.clone()),
        access: access_in(&grant.access).map_err(|_| InviteError::Unknown)?,
        redeemer: grant.redeemer.clone(),
    })
}

pub(crate) fn message_out(message: &Message) -> MessageDto {
    MessageDto { id: message.id, author: message.author.clone(), body: message.body.clone(), at_ms: message.at_ms }
}

pub(crate) fn message_in(message: &MessageDto) -> Message {
    Message { id: message.id, author: message.author.clone(), body: message.body.clone(), at_ms: message.at_ms }
}

pub(crate) fn conversation_error_kind(error: &ConversationError) -> &'static str {
    match error {
        ConversationError::Absent => "absent",
        ConversationError::Unsupported => "unsupported",
        ConversationError::Unknown => "unknown",
        ConversationError::Refused => "refused",
    }
}

pub(crate) fn text_error_kind(error: &TextError) -> &'static str {
    match error {
        TextError::Absent => "absent",
        TextError::Unknown => "unknown",
        TextError::Invalid => "invalid",
    }
}

pub(crate) fn invite_error_kind(error: &InviteError) -> &'static str {
    match error {
        InviteError::Absent => "absent",
        InviteError::Unknown => "unknown",
        InviteError::Expired => "expired",
        InviteError::Revoked => "revoked",
        InviteError::AlreadyRedeemed => "already_redeemed",
        InviteError::UnknownInviteOrGrant => "unknown_invite_or_grant",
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
