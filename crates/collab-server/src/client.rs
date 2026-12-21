//! The client side of the transport: the same `craft_live::Session` and `Presence` traits over a
//! socket instead of `MockHub`, so the app's room and the adapter do not change shape.
//!
//! Calls are synchronous: one request, one reply. A broken link is remembered and reopened on the
//! next call with the stored URL and token, which is what a `Join::Session` resume needs after a
//! transport failure.

use std::collections::BTreeMap;
use std::fmt;
use std::io::{ErrorKind, Write};
use std::net::TcpStream;
use std::sync::Mutex;
use std::time::Duration;

use base64::{Engine as _, engine::general_purpose::STANDARD};
use craft_live::{
    Access, Body, ConversationError, ConversationId, Conversations, DocumentId, Entry, Frame, GrantId, Invite, InviteError, InviteId, InviteKey,
    Invites, JoinRequest, Joined, Lock, Message, OpenOutcome, PeerPresence, Presence, PresenceError, Preview, Scope, Sequence, Session as Contract,
    SessionError, SessionId, TextError, TextId, TextOp, TextState, Texts,
};
use sha1::{Digest, Sha1};

use crate::protocol::{self, Call, Reply, Request, Response, Resume};
use crate::server::target;
use crate::wire;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
const IO_TIMEOUT: Duration = Duration::from_secs(10);
const GUID: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";

/// Why the transport could not connect or answer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ClientError {
    /// The URL is not a `ws://host:port/path`.
    Url(String),
    /// The socket failed.
    Io(String),
    /// The relay refused the token (missing, expired, wrong document or signature).
    Auth,
    /// The relay answered something this client cannot read.
    Protocol(String),
}

impl fmt::Display for ClientError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ClientError::Url(message) | ClientError::Io(message) | ClientError::Protocol(message) => f.write_str(message),
            ClientError::Auth => f.write_str("the relay refused the token"),
        }
    }
}

impl std::error::Error for ClientError {}

/// A relay connection written against the contract traits.
pub struct RemoteSession {
    url: String,
    token: String,
    document: DocumentId,
    link: Mutex<Option<Link>>,
    /// The session this connection joined, remembered so the session-less `Invites` calls can
    /// name it. A guest leaves it empty until it joins.
    session: Mutex<Option<SessionId>>,
    /// The client's mirror of the text surface. The relay is authoritative for the resolved
    /// string; this store only answers `state`, which the opaque contract keeps local to a replica.
    texts: gridcraft_collab_adapter::TextStore,
}

struct Link {
    stream: TcpStream,
    next: u64,
}

impl RemoteSession {
    /// Dial the relay and present `token`. A refused token fails here, before any call.
    pub fn connect(url: &str, token: &str, document: DocumentId) -> Result<RemoteSession, ClientError> {
        let texts = gridcraft_collab_adapter::TextStore::new(document.clone());
        let client =
            RemoteSession { url: url.to_owned(), token: token.to_owned(), document, link: Mutex::new(None), session: Mutex::new(None), texts };
        let link = client.open()?;
        *client.lock() = Some(link);
        Ok(client)
    }

    /// Dial the relay as a guest: the invite key is the credential, and no cabinet account is
    /// needed. The first `arrive` previews the link and fixes the document this connection
    /// serves; the caller may then `open` the key and join with the access it grants.
    pub fn connect_guest(url: &str, key: &str) -> Result<(RemoteSession, Preview), ClientError> {
        let mut client = RemoteSession {
            url: url.to_owned(),
            token: key.to_owned(),
            document: DocumentId::new(""),
            link: Mutex::new(None),
            session: Mutex::new(None),
            texts: gridcraft_collab_adapter::TextStore::new(""),
        };
        let link = client.open()?;
        *client.lock() = Some(link);
        let preview = match client.call(Call::Arrive { key: key.to_owned() })? {
            Reply::Previewed { preview } => {
                protocol::preview_in(&preview).map_err(|_| ClientError::Protocol("the relay sent no preview".to_owned()))?
            }
            _ => return Err(ClientError::Protocol("the relay did not answer an arrival".to_owned())),
        };
        client.document = preview.document.clone();
        client.texts = gridcraft_collab_adapter::TextStore::new(client.document.clone());
        Ok((client, preview))
    }

    /// Drop the socket and dial again; the next `Join::Session` resumes from the relay's ack.
    pub fn reconnect(&self) -> Result<(), ClientError> {
        *self.lock() = None;
        let link = self.open()?;
        *self.lock() = Some(link);
        Ok(())
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Option<Link>> {
        self.link.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn open(&self) -> Result<Link, ClientError> {
        let (host, addr, path) = target(&self.url).map_err(ClientError::Url)?;
        let mut stream = TcpStream::connect_timeout(&addr, CONNECT_TIMEOUT).map_err(|error| ClientError::Io(error.to_string()))?;
        let _ = stream.set_read_timeout(Some(IO_TIMEOUT));
        let _ = stream.set_write_timeout(Some(IO_TIMEOUT));
        let key = STANDARD.encode([wire::mask(), wire::mask()].concat());
        let request = format!(
            "GET {path} HTTP/1.1\r\nHost: {host}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: {key}\r\nSec-WebSocket-Version: 13\r\nAuthorization: Bearer {}\r\n\r\n",
            self.token
        );
        stream.write_all(request.as_bytes()).map_err(|error| ClientError::Io(error.to_string()))?;
        let head = wire::read_head(&mut stream).map_err(|error| ClientError::Io(error.to_string()))?;
        if head.lines().next().is_some_and(|line| line.contains(" 401 ")) {
            return Err(ClientError::Auth);
        }
        if !head.lines().next().is_some_and(|line| line.contains(" 101 ")) {
            return Err(ClientError::Protocol("the relay did not switch protocols".to_owned()));
        }
        let accept = head.lines().find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.trim().eq_ignore_ascii_case("sec-websocket-accept").then(|| value.trim().to_owned())
        });
        let expected = STANDARD.encode(Sha1::digest(format!("{key}{GUID}").as_bytes()));
        if accept.as_deref() != Some(expected.as_str()) {
            return Err(ClientError::Protocol("the relay's accept key does not match".to_owned()));
        }
        Ok(Link { stream, next: 1 })
    }

    fn call(&self, call: Call) -> Result<Reply, ClientError> {
        self.exchange(call).map(|(reply, _)| reply)
    }

    /// Send one request and read its reply, collecting any snapshot parts the relay streams ahead
    /// of it. A join or a subscription below the relay's compaction point receives the snapshot
    /// split across several messages; every other call sees exactly one reply and no parts.
    fn exchange(&self, call: Call) -> Result<(Reply, Vec<Reply>), ClientError> {
        let mut slot = self.lock();
        if slot.is_none() {
            *slot = Some(self.open()?);
        }
        let link = slot.as_mut().ok_or_else(|| ClientError::Io("the link did not open".to_owned()))?;
        let id = link.next;
        link.next = link.next.saturating_add(1);
        let bytes = serde_json::to_vec(&Request { id, call }).map_err(|error| ClientError::Protocol(error.to_string()))?;
        let outcome = (|| {
            wire::write_frame(&mut link.stream, 0x1, &bytes, true).map_err(|error| ClientError::Io(error.to_string()))?;
            let mut parts = Vec::new();
            loop {
                let reply = read_message(&mut link.stream)?;
                let response: Response = serde_json::from_slice(&reply).map_err(|error| ClientError::Protocol(error.to_string()))?;
                match response {
                    Response::Ok { id: answered, reply } if answered == id => {
                        if let Reply::SnapshotPart { .. } | Reply::EntryPart { .. } = &reply {
                            parts.push(reply);
                            continue;
                        }
                        return Ok((reply, parts));
                    }
                    Response::Ok { .. } => return Err(ClientError::Protocol("the relay answered another request".to_owned())),
                    Response::Error { kind, message, .. } => return Err(ClientError::Protocol(format!("{kind}: {message}"))),
                }
            }
        })();
        if outcome.is_err() {
            // A broken or refused call makes the socket unusable; the next call dials again.
            *slot = None;
        }
        outcome
    }
}

impl Contract for RemoteSession {
    fn join(&self, document: &DocumentId, request: &JoinRequest) -> Result<Joined, SessionError> {
        self.same_document(document)?;
        let resume = match &request.resume {
            craft_live::Join::New => Resume::New,
            craft_live::Join::After(sequence) => Resume::After { sequence: sequence.0 },
            craft_live::Join::Session(session) => Resume::Session { session: session.as_str().to_owned() },
        };
        let call = Call::Join {
            document: document.as_str().to_owned(),
            display: request.display.clone(),
            role: protocol::role_out(request.role).to_owned(),
            resume,
        };
        match self.exchange(call).map_err(transport)? {
            (reply @ Reply::Joined { .. }, parts) => {
                let mut joined = protocol::joined_in(&reply).map_err(SessionError::Invalid)?;
                let mut entries = assemble(parts)?;
                entries.append(&mut joined.tail);
                joined.tail = entries;
                *self.session_slot() = Some(joined.session.clone());
                Ok(joined)
            }
            _ => Err(SessionError::Invalid("the relay did not answer a join".to_owned())),
        }
    }
    fn acquire(&self, document: &DocumentId, session: &SessionId, scope: &Scope, ttl_ms: u64) -> Result<Lock, SessionError> {
        self.same_document(document)?;
        let call =
            Call::Acquire { document: document.as_str().to_owned(), session: session.as_str().to_owned(), scope: scope.as_str().to_owned(), ttl_ms };
        self.lock_reply(call)
    }

    fn refresh(&self, document: &DocumentId, session: &SessionId, scope: &Scope, ttl_ms: u64) -> Result<Lock, SessionError> {
        self.same_document(document)?;
        let call =
            Call::Refresh { document: document.as_str().to_owned(), session: session.as_str().to_owned(), scope: scope.as_str().to_owned(), ttl_ms };
        self.lock_reply(call)
    }

    fn release(&self, document: &DocumentId, session: &SessionId, scope: &Scope) -> Result<(), SessionError> {
        self.same_document(document)?;
        let call = Call::Release { document: document.as_str().to_owned(), session: session.as_str().to_owned(), scope: scope.as_str().to_owned() };
        self.done(call)
    }

    fn submit(&self, document: &DocumentId, session: &SessionId, body: craft_live::Body) -> Result<Sequence, SessionError> {
        match self.submit_in_parts(document, session, body, crate::changes::MAX_PART_BYTES, None)? {
            Some(sequence) => Ok(sequence),
            None => Err(SessionError::Invalid("the change set was not submitted whole".to_owned())),
        }
    }

    fn leave(&self, document: &DocumentId, session: &SessionId) -> Result<(), SessionError> {
        self.same_document(document)?;
        let call = Call::Leave { document: document.as_str().to_owned(), session: session.as_str().to_owned() };
        self.done(call)
    }
}

impl Presence for RemoteSession {
    fn publish(&self, document: &DocumentId, session: &SessionId, kind: &str, payload: Vec<u8>) -> Result<(), PresenceError> {
        if document != &self.document {
            return Err(PresenceError::Absent);
        }
        let call = Call::Publish {
            document: document.as_str().to_owned(),
            session: session.as_str().to_owned(),
            kind: kind.to_owned(),
            payload: protocol::encode(&payload),
        };
        self.call(call).map(|_| ()).map_err(|error| match error {
            ClientError::Protocol(message) if message.starts_with("unknown_session") => PresenceError::UnknownSession,
            _ => PresenceError::Absent,
        })
    }

    fn snapshot(&self, document: &DocumentId) -> Result<Vec<PeerPresence>, PresenceError> {
        if document != &self.document {
            return Err(PresenceError::Absent);
        }
        let call = Call::Snapshot { document: document.as_str().to_owned() };
        match self.call(call) {
            Ok(Reply::Presence { peers }) => {
                peers.iter().map(protocol::presence_in).collect::<Result<Vec<_>, _>>().map_err(|_| PresenceError::Absent)
            }
            _ => Err(PresenceError::Absent),
        }
    }

    fn leave(&self, document: &DocumentId, session: &SessionId) -> Result<(), PresenceError> {
        if document != &self.document {
            return Err(PresenceError::Absent);
        }
        let call = Call::PresenceLeave { document: document.as_str().to_owned(), session: session.as_str().to_owned() };
        self.call(call).map(|_| ()).map_err(|_| PresenceError::Absent)
    }
}

/// The invite contract over the socket. `mint` and the two revokes name the session the
/// connection joined, so the relay can refuse a viewer; `arrive` and `open` need no session, so a
/// guest connection (one authenticated by an invite key) can preview and redeem.
impl Invites for RemoteSession {
    fn mint(&self, document: &DocumentId, access: Access, expires_at_ms: Option<u64>) -> Result<(Invite, InviteKey), InviteError> {
        self.same_invite_document(document)?;
        let session = self.session_id()?;
        let call = Call::Mint {
            document: document.as_str().to_owned(),
            session: session.as_str().to_owned(),
            access: protocol::access_out(access).to_owned(),
            expires_at_ms,
        };
        match self.call(call).map_err(invite_transport)? {
            Reply::Minted { invite, key } => Ok((protocol::invite_in(&invite)?, InviteKey::new(key))),
            _ => Err(InviteError::Absent),
        }
    }

    fn arrive(&self, key: &InviteKey) -> Result<Preview, InviteError> {
        match self.call(Call::Arrive { key: key.as_str().to_owned() }).map_err(invite_transport)? {
            Reply::Previewed { preview } => protocol::preview_in(&preview),
            _ => Err(InviteError::Absent),
        }
    }

    fn open(&self, key: &InviteKey, redeemer: &str) -> Result<OpenOutcome, InviteError> {
        let call = Call::Open { key: key.as_str().to_owned(), redeemer: redeemer.to_owned() };
        match self.call(call).map_err(invite_transport)? {
            Reply::Opened { replayed, grant } => {
                let grant = protocol::grant_in(&grant)?;
                Ok(if replayed { OpenOutcome::Replayed(grant) } else { OpenOutcome::Granted(grant) })
            }
            _ => Err(InviteError::Absent),
        }
    }

    fn revoke(&self, invite: &InviteId) -> Result<(), InviteError> {
        let session = self.session_id()?;
        let call =
            Call::Revoke { document: self.document.as_str().to_owned(), session: session.as_str().to_owned(), invite: invite.as_str().to_owned() };
        match self.call(call).map_err(invite_transport)? {
            Reply::Done => Ok(()),
            _ => Err(InviteError::Absent),
        }
    }

    fn revoke_grant(&self, grant: &GrantId) -> Result<(), InviteError> {
        let session = self.session_id()?;
        let call =
            Call::RevokeGrant { document: self.document.as_str().to_owned(), session: session.as_str().to_owned(), grant: grant.as_str().to_owned() };
        match self.call(call).map_err(invite_transport)? {
            Reply::Done => Ok(()),
            _ => Err(InviteError::Absent),
        }
    }
}

/// The conversation contract over the socket. The connection's admitted session names the
/// reader and the poster; the relay refuses a non-editor post and always takes the author from
/// the session display, so `author` is only the contract's local label here.
impl Conversations for RemoteSession {
    fn conversation_for(&self, document: &DocumentId) -> Result<Option<ConversationId>, ConversationError> {
        if document != &self.document {
            return Err(ConversationError::Absent);
        }
        let session = self.conversation_session()?;
        let call = Call::Conversation { document: document.as_str().to_owned(), session: session.as_str().to_owned() };
        match self.call(call).map_err(conversation_transport)? {
            Reply::Conversation { conversation } => Ok(conversation.map(ConversationId::new)),
            _ => Err(ConversationError::Absent),
        }
    }

    fn read(&self, conversation: &ConversationId, since: Option<u64>) -> Result<Vec<Message>, ConversationError> {
        let session = self.conversation_session()?;
        let call = Call::ReadConversation {
            document: self.document.as_str().to_owned(),
            session: session.as_str().to_owned(),
            conversation: conversation.as_str().to_owned(),
            since,
        };
        match self.call(call).map_err(conversation_transport)? {
            Reply::Messages { messages } => Ok(messages.iter().map(protocol::message_in).collect()),
            _ => Err(ConversationError::Absent),
        }
    }

    fn post(&self, conversation: &ConversationId, _author: &str, body: &str) -> Result<Message, ConversationError> {
        let session = self.conversation_session()?;
        let call = Call::Post {
            document: self.document.as_str().to_owned(),
            session: session.as_str().to_owned(),
            conversation: conversation.as_str().to_owned(),
            body: body.to_owned(),
        };
        match self.call(call).map_err(conversation_transport)? {
            Reply::Posted { message } => Ok(protocol::message_in(&message)),
            _ => Err(ConversationError::Absent),
        }
    }
}

impl Texts for RemoteSession {
    fn create(&self, document: &DocumentId, text: &TextId) -> Result<TextState, TextError> {
        self.text_document(document)?;
        let session = self.session_slot().clone().ok_or(TextError::Absent)?;
        let call = Call::CreateText { document: document.as_str().to_owned(), session: session.as_str().to_owned(), text: text.as_str().to_owned() };
        self.call(call).map_err(text_transport)?;
        self.texts.ensure(text)
    }

    fn apply(&self, document: &DocumentId, text: &TextId, op: &TextOp) -> Result<TextState, TextError> {
        self.text_document(document)?;
        let session = self.session_slot().clone().ok_or(TextError::Absent)?;
        let call = Call::ApplyText {
            document: document.as_str().to_owned(),
            session: session.as_str().to_owned(),
            text: text.as_str().to_owned(),
            operation: protocol::TextOpDto::of(op),
        };
        self.call(call).map_err(text_transport)?;
        self.texts.ensure(text)?;
        self.texts.merge_op(text, op)
    }

    fn state(&self, document: &DocumentId, text: &TextId) -> Result<TextState, TextError> {
        self.text_document(document)?;
        self.texts.snapshot(text).ok_or(TextError::Unknown)
    }

    fn text(&self, document: &DocumentId, text: &TextId) -> Result<String, TextError> {
        self.text_document(document)?;
        let session = self.session_slot().clone().ok_or(TextError::Absent)?;
        let call = Call::ReadText { document: document.as_str().to_owned(), session: session.as_str().to_owned(), text: text.as_str().to_owned() };
        match self.call(call).map_err(text_transport)? {
            Reply::Text { text } => Ok(text),
            _ => Err(TextError::Invalid),
        }
    }
}

impl RemoteSession {
    /// Submit one change set. A command body whose payload is above `chunk` bytes is split into
    /// [`Call::SubmitPart`] messages, so no request frame crosses the transport limit; the relay
    /// joins the parts and applies the set once, at one version. `upto` stops before the last part
    /// and answers `None`, and a later call with the same body resumes the same submission: the
    /// name is derived from the bytes, so a repeated part is a no-op and a lost reply never
    /// applies the set twice.
    pub fn submit_in_parts(
        &self,
        document: &DocumentId,
        session: &SessionId,
        body: Body,
        chunk: usize,
        upto: Option<u32>,
    ) -> Result<Option<Sequence>, SessionError> {
        self.same_document(document)?;
        let payload = match &body {
            Body::Command { payload, .. } => payload.clone(),
            _ => return self.submit_one(document, session, body).map(Some),
        };
        let chunk = chunk.clamp(1, crate::changes::MAX_PART_BYTES);
        if payload.len() <= chunk {
            return self.submit_one(document, session, body).map(Some);
        }
        if payload.len() > crate::changes::MAX_SUBMISSION_BYTES {
            return Err(SessionError::Invalid(format!(
                "the change set is {} bytes, above the {} byte chunked submission budget; it is refused here instead of being sent whole",
                payload.len(),
                crate::changes::MAX_SUBMISSION_BYTES
            )));
        }
        let total =
            u32::try_from(payload.len().div_ceil(chunk)).map_err(|_| SessionError::Invalid("the change set needs too many parts".to_owned()))?;
        if total > crate::changes::MAX_PARTS {
            return Err(SessionError::Invalid(format!("the change set needs {total} parts, above the {} part budget", crate::changes::MAX_PARTS)));
        }
        let change = submission_id(&payload, total);
        let last = upto.map_or(total - 1, |bound| bound.min(total - 1));
        let mut sequence = None;
        for index in 0..=last {
            let start = index as usize * chunk;
            let end = (start + chunk).min(payload.len());
            let call = Call::SubmitPart {
                document: document.as_str().to_owned(),
                session: session.as_str().to_owned(),
                change: change.clone(),
                index,
                total,
                payload: protocol::encode(&payload[start..end]),
            };
            match self.call(call).map_err(transport)? {
                Reply::Part { change: echoed, index: at, total: seen, sequence: landed } => {
                    if echoed != change || at != index || seen != total {
                        return Err(SessionError::Invalid("the relay's part acknowledgement does not match the set".to_owned()));
                    }
                    if let Some(value) = landed {
                        sequence = Some(Sequence(value));
                    }
                }
                _ => return Err(SessionError::Invalid("the relay did not acknowledge the change-set part".to_owned())),
            }
        }
        Ok(sequence)
    }

    fn submit_one(&self, document: &DocumentId, session: &SessionId, body: Body) -> Result<Sequence, SessionError> {
        let call = Call::Submit { document: document.as_str().to_owned(), session: session.as_str().to_owned(), body: protocol::body_out(&body) };
        match self.call(call).map_err(transport)? {
            Reply::Sequence { sequence } => Ok(Sequence(sequence)),
            _ => Err(SessionError::Invalid("the relay did not answer a sequence".to_owned())),
        }
    }

    fn text_document(&self, document: &DocumentId) -> Result<(), TextError> {
        if document == &self.document { Ok(()) } else { Err(TextError::Unknown) }
    }

    fn conversation_session(&self) -> Result<SessionId, ConversationError> {
        self.session_slot().clone().ok_or(ConversationError::Absent)
    }

    /// The ordered tail after `after`, served on the already-admitted `session`. This is the tail
    /// subscription the app polls each tick: no join is minted or dropped, and a client below the
    /// relay's compaction point still receives the split snapshot first. The returned entries are
    /// in the relay's frames (a snapshot part run is assembled into one inline snapshot), so
    /// [`gridcraft_collab_server::command_tail`] wraps them exactly like a join tail.
    pub fn subscribe(&self, document: &DocumentId, session: &SessionId, after: Sequence) -> Result<Vec<Entry>, SessionError> {
        self.same_document(document)?;
        let call = Call::Subscribe { document: document.as_str().to_owned(), session: session.as_str().to_owned(), after: after.0 };
        let (reply, parts) = self.exchange(call).map_err(transport)?;
        let mut entries = match reply {
            Reply::Tail { entries, .. } => entries.iter().map(protocol::entry_in).collect::<Result<Vec<_>, _>>().map_err(SessionError::Invalid)?,
            _ => return Err(SessionError::Invalid("the relay did not answer a tail".to_owned())),
        };
        let mut assembled = assemble(parts)?;
        assembled.append(&mut entries);
        Ok(assembled)
    }

    fn same_document(&self, document: &DocumentId) -> Result<(), SessionError> {
        if document == &self.document {
            Ok(())
        } else {
            Err(SessionError::Invalid(format!("this connection serves `{}`, not `{document}`", self.document)))
        }
    }

    fn session_slot(&self) -> std::sync::MutexGuard<'_, Option<SessionId>> {
        self.session.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn session_id(&self) -> Result<SessionId, InviteError> {
        self.session_slot().clone().ok_or(InviteError::Absent)
    }

    fn same_invite_document(&self, document: &DocumentId) -> Result<(), InviteError> {
        if document == &self.document { Ok(()) } else { Err(InviteError::Absent) }
    }

    fn lock_reply(&self, call: Call) -> Result<Lock, SessionError> {
        match self.call(call).map_err(transport)? {
            Reply::Lock { scope, session, expires_in_ms } => Ok(Lock { scope: Scope::new(scope), session: SessionId::new(session), expires_in_ms }),
            _ => Err(SessionError::Invalid("the relay did not answer a lock".to_owned())),
        }
    }

    fn done(&self, call: Call) -> Result<(), SessionError> {
        match self.call(call).map_err(transport)? {
            Reply::Done => Ok(()),
            _ => Err(SessionError::Invalid("the relay did not acknowledge".to_owned())),
        }
    }
}

/// Assemble the framed parts the relay streamed ahead of a join or tail reply into the entries
/// they name: a snapshot run becomes one inline snapshot at its compaction version, and each
/// change-set run becomes one entry at the set's own version. An empty run means the frame was
/// inline; an incomplete, repeated or mixed run is refused rather than applied truncated, so a
/// lost part never installs half an image and never moves a version on its own.
pub(crate) fn assemble(parts: Vec<Reply>) -> Result<Vec<Entry>, SessionError> {
    let mut snapshot = Vec::new();
    let mut snapshot_sequence = None;
    let mut changes: BTreeMap<u64, Vec<crate::changes::Part>> = BTreeMap::new();
    let mut order: Vec<u64> = Vec::new();
    for reply in parts {
        match reply {
            Reply::SnapshotPart { sequence, version, index, total, payload } => {
                let slice = protocol::decode(&payload).map_err(SessionError::Invalid)?;
                snapshot_sequence.get_or_insert(sequence);
                snapshot.push(crate::snapshot::Part { version, index, total, slice });
            }
            Reply::EntryPart { sequence, version, index, total, payload } => {
                if sequence != version {
                    return Err(SessionError::Invalid("a change-set part names another version".to_owned()));
                }
                let slice = protocol::decode(&payload).map_err(SessionError::Invalid)?;
                if !changes.contains_key(&version) {
                    order.push(version);
                }
                changes.entry(version).or_default().push(crate::changes::Part { version, index, total, slice });
            }
            _ => {}
        }
    }
    let mut out = Vec::new();
    if !snapshot.is_empty() {
        let at = snapshot_sequence.ok_or_else(|| SessionError::Invalid("the snapshot parts carry no sequence".to_owned()))?;
        let bytes = crate::snapshot::assemble(&snapshot).ok_or_else(|| SessionError::Invalid("the snapshot parts are incomplete".to_owned()))?;
        out.push(Entry { sequence: Sequence(at), body: Body::Frame(Frame::new(bytes)) });
    }
    for version in order {
        let group = changes.remove(&version).unwrap_or_default();
        let bytes = crate::changes::assemble(&group)
            .ok_or_else(|| SessionError::Invalid(format!("the change-set parts of version {version} are incomplete")))?;
        out.push(Entry { sequence: Sequence(version), body: Body::Frame(Frame::new(bytes)) });
    }
    Ok(out)
}

fn transport(error: ClientError) -> SessionError {
    match error {
        ClientError::Auth => SessionError::UnknownSession,
        ClientError::Protocol(message) if message.starts_with("read_only") => SessionError::ReadOnly,
        ClientError::Protocol(message) if message.starts_with("unknown_session") => SessionError::UnknownSession,
        other => SessionError::Invalid(other.to_string()),
    }
}

/// Map a transport refusal onto the conversation contract. `Refused` covers an authorization
/// refusal (a non-editor post) and a body the relay will not take; `Unknown` a foreign id.
fn text_transport(error: ClientError) -> TextError {
    match error {
        ClientError::Auth => TextError::Absent,
        ClientError::Protocol(message) if message.starts_with("unknown_session") || message.starts_with("absent") => TextError::Absent,
        ClientError::Protocol(message) if message.starts_with("unknown") => TextError::Unknown,
        _ => TextError::Invalid,
    }
}

fn conversation_transport(error: ClientError) -> ConversationError {
    match error {
        ClientError::Auth => ConversationError::Absent,
        ClientError::Protocol(message) if message.starts_with("refused") || message.starts_with("read_only") => ConversationError::Refused,
        ClientError::Protocol(message) if message.starts_with("unknown") => ConversationError::Unknown,
        ClientError::Protocol(message) if message.starts_with("unsupported") => ConversationError::Unsupported,
        ClientError::Protocol(message) if message.starts_with("absent") => ConversationError::Absent,
        _ => ConversationError::Absent,
    }
}

/// Map a transport refusal onto the invite contract. The contract has no "forbidden" variant, so
/// an authorization refusal (only an editor mints) surfaces as `Absent`: this relay will not do
/// it for this connection. The named refusals keep their exact meaning.
fn invite_transport(error: ClientError) -> InviteError {
    match error {
        ClientError::Auth => InviteError::Absent,
        ClientError::Protocol(message) if message.starts_with("unknown_invite_or_grant") => InviteError::UnknownInviteOrGrant,
        ClientError::Protocol(message) if message.starts_with("already_redeemed") => InviteError::AlreadyRedeemed,
        ClientError::Protocol(message) if message.starts_with("revoked") => InviteError::Revoked,
        ClientError::Protocol(message) if message.starts_with("expired") => InviteError::Expired,
        ClientError::Protocol(message) if message.starts_with("unknown") => InviteError::Unknown,
        _ => InviteError::Absent,
    }
}

/// The name a chunked submission travels under. It is derived from the bytes and the part count,
/// so a retry after a lost reply resumes the same set instead of authoring a second one.
fn submission_id(payload: &[u8], total: u32) -> String {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for byte in payload {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01B3);
    }
    format!("{total}-{hash:016x}")
}

fn read_message(stream: &mut TcpStream) -> Result<Vec<u8>, ClientError> {
    loop {
        match wire::read_frame(stream, false) {
            Ok(Some((0x1 | 0x2, payload))) => return Ok(payload),
            Ok(Some((0x8, _))) => return Err(ClientError::Io("the relay closed the socket".to_owned())),
            Ok(Some((0x9, payload))) => {
                wire::write_frame(stream, 0xA, &payload, true).map_err(|error| ClientError::Io(error.to_string()))?;
            }
            Ok(_) => continue,
            Err(error) if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                return Err(ClientError::Io("the relay did not answer in time".to_owned()));
            }
            Err(error) => return Err(ClientError::Io(error.to_string())),
        }
    }
}
