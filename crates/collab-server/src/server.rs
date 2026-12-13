//! The WebSocket/JWT host side: one text frame is one JSON request, one reply. A closing socket
//! keeps the session so a reconnect under the same cabinet `sid` resumes from its acknowledged
//! version.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{ErrorKind, Write};
use std::net::{SocketAddr, TcpListener, TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;
#[cfg(not(target_arch = "wasm32"))]
use std::time::UNIX_EPOCH;

use base64::{Engine as _, engine::general_purpose::STANDARD};
use craft_live::{
    Body, ConversationId, Conversations, DocumentId, GrantId, InviteId, InviteKey, Invites, OpenOutcome, Presence, Role, Scope, Session, SessionId,
    TextId, Texts,
};
use sha1::{Digest, Sha1};

use crate::auth::{self, Claims};
use crate::changes;
use crate::protocol::{self, Call, Reply, Request, Response, Resume};
use crate::relay::LiveRelay;
use crate::wire::{read_frame, read_head, write_frame};

const GUID: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";

pub struct Server {
    addr: SocketAddr,
    shutdown: Arc<AtomicBool>,
}

impl Server {
    /// Bind a loopback listener and serve `relay` until the handle is dropped or shut down.
    pub fn serve(relay: LiveRelay, document: DocumentId, secret: Vec<u8>) -> std::io::Result<Server> {
        let listener = TcpListener::bind(("127.0.0.1", 0))?;
        listener.set_nonblocking(true)?;
        let addr = listener.local_addr()?;
        let shutdown = Arc::new(AtomicBool::new(false));
        let relay = Arc::new(relay);
        let secret = Arc::new(secret);
        let document = Arc::new(document.as_str().to_owned());
        // Guest sids that have redeemed an invite. Keyed by the stable sid derived from the key,
        // so a reconnect under the same link keeps its admission and an unopened key cannot join.
        let opened: Arc<Mutex<BTreeSet<String>>> = Arc::new(Mutex::new(BTreeSet::new()));
        // Change-set parts held between messages. A set large enough to need them is applied
        // once, when its last part lands, so it takes one version like any other set.
        let pending: Arc<Mutex<Submissions>> = Arc::new(Mutex::new(Submissions::default()));
        let flag = shutdown.clone();
        thread::Builder::new().name("gridcraft-collab-server".into()).spawn(move || {
            while !flag.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let (relay, secret, document, opened) = (relay.clone(), secret.clone(), document.clone(), opened.clone());
                        let pending = pending.clone();
                        let _ = thread::Builder::new().name("gridcraft-collab-link".into()).spawn(move || {
                            if let Ok(probe) = stream.try_clone()
                                && let Ok(claims) = handshake(probe, &relay, &secret, &document)
                            {
                                links(stream, &relay, &claims, &opened, &pending);
                            }
                        });
                    }
                    Err(error) if error.kind() == ErrorKind::WouldBlock => thread::sleep(Duration::from_millis(20)),
                    Err(_) => break,
                }
            }
        })?;
        Ok(Server { addr, shutdown })
    }

    pub fn url(&self) -> String {
        format!("ws://{}/", self.addr)
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::Relaxed);
    }
}

fn handshake(mut stream: TcpStream, relay: &LiveRelay, secret: &[u8], document: &str) -> Result<Claims, ()> {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
    let head = read_head(&mut stream).map_err(|_| ())?;
    let mut lines = head.lines();
    let request = lines.next().ok_or(())?;
    let mut parts = request.split_whitespace();
    let (Some(method), Some(target), Some(_)) = (parts.next(), parts.next(), parts.next()) else { return Err(()) };
    // The health surface is a plain GET, not an upgrade: answer it and close, so a probe costs no
    // token and never becomes a session. The room is read only when the route matches, so an
    // upgrade does not take the relay's lock for a snapshot nobody asked for.
    if crate::health::serves(target)
        && let Some(reply) = crate::health::answer(&relay.health(), method, target)
    {
        let _ = write_head(&mut stream, &crate::health::render(&reply));
        return Err(());
    }
    let mut headers = Vec::new();
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            headers.push((name.trim().to_ascii_lowercase(), value.trim().to_owned()));
        }
    }
    let header = |name: &str| headers.iter().find(|(key, _)| key == name).map(|(_, value)| value.as_str());
    let key = header("sec-websocket-key").ok_or(())?;
    let token = header("authorization").and_then(|value| value.strip_prefix("Bearer ")).map(str::to_owned).or_else(|| query_token(target));
    let Some(token) = token else {
        let _ = write_head(&mut stream, "HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
        return Err(());
    };
    let claims = match auth::verify(&token, secret, now_seconds(), document) {
        Ok(claims) => claims,
        // A token that is not a cabinet JWT may be an invite key: a guest presents the link
        // itself, with no account. The preview names the document and the access it grants.
        Err(_) => match guest_claims(relay, &token, document) {
            Some(claims) => claims,
            None => {
                let _ = write_head(&mut stream, "HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                return Err(());
            }
        },
    };
    let accept = STANDARD.encode(Sha1::digest(format!("{key}{GUID}").as_bytes()));
    let response = format!("HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n");
    write_head(&mut stream, &response).map_err(|_| ())?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(120)));
    Ok(claims)
}

/// Resolve an invite key into guest claims. The key is a capability, so the connection names no
/// account; the preview fixes the document and the access, and a stable `sid` lets a reconnect
/// resume the same session.
fn guest_claims(relay: &LiveRelay, key: &str, document: &str) -> Option<Claims> {
    let preview = relay.arrive(&InviteKey::new(key)).ok()?;
    if preview.document.as_str() != document {
        return None;
    }
    use std::hash::{DefaultHasher, Hash, Hasher};
    let mut hasher = DefaultHasher::new();
    key.hash(&mut hasher);
    let sid = format!("guest-{:016x}", hasher.finish());
    Some(Claims {
        sub: format!("guest:{sid}"),
        app: auth::APP.to_owned(),
        doc: preview.document.as_str().to_owned(),
        role: crate::protocol::access_role(preview.access),
        sid,
        exp: u64::MAX,
    })
}

fn write_head(stream: &mut TcpStream, head: &str) -> std::io::Result<()> {
    stream.write_all(head.as_bytes())
}

fn query_token(target: &str) -> Option<String> {
    target.split_once('?')?.1.split('&').find_map(|pair| pair.strip_prefix("token=").map(str::to_owned))
}

#[cfg(not(target_arch = "wasm32"))]
#[allow(clippy::disallowed_methods, reason = "the socket server is native-only; JWT `exp` needs the wall clock")]
fn now_seconds() -> u64 {
    web_time::SystemTime::now().duration_since(UNIX_EPOCH).map(|elapsed| elapsed.as_secs()).unwrap_or(0)
}

#[cfg(target_arch = "wasm32")]
fn now_seconds() -> u64 {
    0
}

fn links(mut stream: TcpStream, relay: &LiveRelay, claims: &Claims, opened: &Mutex<BTreeSet<String>>, pending: &Mutex<Submissions>) {
    loop {
        match read_frame(&mut stream, true) {
            Ok(Some((0x1 | 0x2, payload))) => {
                let Ok(text) = std::str::from_utf8(&payload) else { break };
                let Ok(request) = serde_json::from_str::<Request>(text) else { break };
                let mut broken = false;
                for response in expand(dispatch(relay, claims, request, opened, pending)) {
                    let Ok(bytes) = serde_json::to_vec(&response) else {
                        broken = true;
                        break;
                    };
                    if write_frame(&mut stream, 0x1, &bytes, false).is_err() {
                        broken = true;
                        break;
                    }
                }
                if broken {
                    break;
                }
            }
            Ok(Some((0x8, _))) => {
                let _ = write_frame(&mut stream, 0x8, &[], false);
                break;
            }
            Ok(Some((0x9, payload))) => {
                if write_frame(&mut stream, 0xA, &payload, false).is_err() {
                    break;
                }
            }
            Ok(Some(_)) | Ok(None) => {}
            Err(_) => break,
        }
    }
}

/// One reply, or a run of parts followed by the reply that names the tail. A snapshot or a
/// change set above one frame travels as [`Reply::SnapshotPart`] or [`Reply::EntryPart`] messages
/// so no single message can exceed the transport's frame limit; a client reads them, assembles the
/// bytes at their own version and then reads the final reply. Every other call is one message.
fn expand(response: Response) -> Vec<Response> {
    let Response::Ok { id, reply } = response else {
        return vec![response];
    };
    match reply {
        Reply::Joined { session, peer, relay, sequence, replica, resumed, tail, locks, protocol: spoken } => {
            let (parts, entries) = split_parts(tail);
            let mut out: Vec<Response> = parts.into_iter().map(|reply| Response::Ok { id, reply }).collect();
            out.push(Response::Ok {
                id,
                reply: Reply::Joined { session, peer, relay, sequence, replica, resumed, tail: entries, locks, protocol: spoken },
            });
            out
        }
        Reply::Tail { sequence, entries } => {
            let (parts, entries) = split_parts(entries);
            let mut out: Vec<Response> = parts.into_iter().map(|reply| Response::Ok { id, reply }).collect();
            out.push(Response::Ok { id, reply: Reply::Tail { sequence, entries } });
            out
        }
        other => vec![Response::Ok { id, reply: other }],
    }
}

/// Separate framed parts from the ordinary tail entries. A part is recognised by the relay's
/// binary header inside its frame, under the snapshot's magic or the change set's; everything else
/// (an inline small set or snapshot) stays in the tail and is read by the adapter as before.
fn split_parts(entries: Vec<protocol::EntryDto>) -> (Vec<Reply>, Vec<protocol::EntryDto>) {
    let mut parts = Vec::new();
    let mut rest = Vec::new();
    for entry in entries {
        let mut split = false;
        if let protocol::BodyDto::Frame { payload } = &entry.body
            && let Ok(bytes) = protocol::decode(payload)
        {
            if let Some(part) = crate::snapshot::parse(&bytes) {
                parts.push(Reply::SnapshotPart {
                    sequence: entry.sequence,
                    version: part.version,
                    index: part.index,
                    total: part.total,
                    payload: protocol::encode(&part.slice),
                });
                split = true;
            } else if let Some(part) = crate::changes::parse(&bytes) {
                parts.push(Reply::EntryPart {
                    sequence: entry.sequence,
                    version: part.version,
                    index: part.index,
                    total: part.total,
                    payload: protocol::encode(&part.slice),
                });
                split = true;
            }
        }
        if !split {
            rest.push(entry);
        }
    }
    (parts, rest)
}

/// Change-set parts held between messages. Keyed by the admitted session and the client's
/// submission name; a finished set remembers the version it landed on, so a retry of a part after
/// a lost reply answers the same version instead of applying the set a second time.
#[derive(Default)]
struct Submissions {
    open: BTreeMap<(String, String), changes::Assembler>,
    done: BTreeMap<(String, String), u64>,
}

impl Submissions {
    /// Bound the finished sets a room remembers; a retry older than this many completed sets is
    /// beyond the transport's retry window and is refused as a fresh set.
    fn remember(&mut self, key: (String, String), sequence: u64) {
        const KEPT: usize = 64;
        if self.done.len() >= KEPT {
            self.done.pop_first();
        }
        self.done.insert(key, sequence);
    }
}

/// One part as a client names it, gathered from the call so the collector keeps a short signature.
struct PartSubmission {
    session: SessionId,
    change: String,
    index: u32,
    total: u32,
    payload: String,
}

/// Collect one part of a change set and apply the whole set once the last part lands. The replica
/// sees one command, so an oversized set takes one version whether it travelled in one message or
/// in five, and a lost part only leaves the set incomplete: no version moves until it is whole.
fn submit_part(
    relay: &LiveRelay,
    document: &DocumentId,
    pending: &Mutex<Submissions>,
    part: PartSubmission,
) -> Result<Reply, (&'static str, String)> {
    let PartSubmission { session, change, index, total, payload } = part;
    let session = &session;
    // A part above the part limit, or a set above the submission budget, is refused by name: the
    // sender keeps its connection and reads why, instead of the socket dying mid-frame.
    let slice = protocol::decode(&payload).map_err(|message| ("invalid", message))?;
    if slice.len() > changes::MAX_PART_BYTES {
        return Err(("too_large", format!("a change-set part is {} bytes, above the {} byte part limit", slice.len(), changes::MAX_PART_BYTES)));
    }
    let key = (session.as_str().to_owned(), change.clone());
    let step = {
        let mut held = pending.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(sequence) = held.done.get(&key) {
            return Ok(Reply::Part { change, index, total, sequence: Some(*sequence) });
        }
        if !held.open.contains_key(&key) {
            const OPEN: usize = 8;
            if held.open.len() >= OPEN {
                return Err(("too_many", "too many unfinished change sets on this room".to_owned()));
            }
            let fresh = changes::Assembler::new(total).map_err(|message| ("invalid", message))?;
            held.open.insert(key.clone(), fresh);
        }
        let assembler = held.open.get_mut(&key).ok_or(("invalid", "the change-set buffer is absent".to_owned()))?;
        if assembler.total() != total {
            return Err(("invalid", format!("the change set is {} parts, not {total}", assembler.total())));
        }
        assembler.accept(index, slice).map_err(|message| ("invalid", message))?
    };
    match step {
        changes::Step::Pending => Ok(Reply::Part { change, index, total, sequence: None }),
        changes::Step::Done(bytes) => {
            let body = Body::Command { scope: Scope::new(gridcraft_collab_adapter::CHANGE_SCOPE), payload: bytes };
            match relay.submit(document, session, body) {
                Ok(sequence) => {
                    let mut held = pending.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                    held.open.remove(&key);
                    held.remember(key, sequence.0);
                    Ok(Reply::Part { change, index, total, sequence: Some(sequence.0) })
                }
                // The buffer stays whole, so a repeat of the last part retries the apply. The
                // usual refusal is a lock the caller has not taken yet, and it moved no version.
                Err(error) => Err((protocol::error_kind(&error), error.to_string())),
            }
        }
    }
}

fn dispatch(relay: &LiveRelay, claims: &Claims, request: Request, opened: &Mutex<BTreeSet<String>>, pending: &Mutex<Submissions>) -> Response {
    let id = request.id;
    if let Some(document) = request.call.document()
        && document != claims.doc.as_str()
    {
        relay.refused();
        return failed(id, "wrong_doc", "the request is for another document");
    }
    let document = DocumentId::new(claims.doc.clone());
    if let Some(session) = request.call.session()
        && !relay.admits(&SessionId::new(session), &claims.sid)
    {
        relay.refused();
        return failed(id, "unknown_session", "this session belongs to another connection");
    }
    if let Call::Join { resume: Resume::Session { session }, .. } = &request.call
        && !relay.admits(&SessionId::new(session.clone()), &claims.sid)
    {
        relay.refused();
        return failed(id, "unknown_session", "this session belongs to another connection");
    }
    // A guest presents a capability, not an account: it may preview and redeem at once, but a
    // fresh join waits for the redemption to record the grant. The redeemed set is keyed by the
    // stable guest sid, so a reconnect after a dropped socket keeps its admission. A resume of an
    // already-admitted session passes, because `admits` proves the sid.
    if claims.is_guest()
        && matches!(&request.call, Call::Join { resume: Resume::New, .. })
        && !opened.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).contains(&claims.sid)
    {
        relay.refused();
        return failed(id, "forbidden", "open the invite before joining a fresh session");
    }
    let result = match request.call {
        Call::Join { .. } => join(relay, claims, &request.call),
        Call::Acquire { session, scope, ttl_ms, .. } => relay
            .acquire(&document, &SessionId::new(session), &craft_live::Scope::new(scope), ttl_ms)
            .map(|lock| Reply::Lock {
                scope: lock.scope.as_str().to_owned(),
                session: lock.session.as_str().to_owned(),
                expires_in_ms: lock.expires_in_ms,
            })
            .map_err(|error| (protocol::error_kind(&error), error.to_string())),
        Call::Refresh { session, scope, ttl_ms, .. } => relay
            .refresh(&document, &SessionId::new(session), &craft_live::Scope::new(scope), ttl_ms)
            .map(|lock| Reply::Lock {
                scope: lock.scope.as_str().to_owned(),
                session: lock.session.as_str().to_owned(),
                expires_in_ms: lock.expires_in_ms,
            })
            .map_err(|error| (protocol::error_kind(&error), error.to_string())),
        Call::Release { session, scope, .. } => relay
            .release(&document, &SessionId::new(session), &craft_live::Scope::new(scope))
            .map(|()| Reply::Done)
            .map_err(|error| (protocol::error_kind(&error), error.to_string())),
        Call::Submit { session, body, .. } => protocol::body_in(&body).map_err(|message| ("invalid", message)).and_then(|body| {
            relay
                .submit(&document, &SessionId::new(session), body)
                .map(|sequence| Reply::Sequence { sequence: sequence.0 })
                .map_err(|error| (protocol::error_kind(&error), error.to_string()))
        }),
        Call::SubmitPart { session, change, index, total, payload, .. } => {
            let session = SessionId::new(session);
            editor(relay, &session, "send a change set")
                .and_then(|()| submit_part(relay, &document, pending, PartSubmission { session, change, index, total, payload }))
        }
        Call::Leave { session, .. } => {
            // A session that leaves drops the parts it had not finished: they were never
            // applied, so nothing is lost and the memory goes back.
            let done = Session::leave(relay, &document, &SessionId::new(session.clone()));
            if done.is_ok() {
                pending.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).open.retain(|(owner, _), _| owner != &session);
            }
            done.map(|()| Reply::Done).map_err(|error| (protocol::error_kind(&error), error.to_string()))
        }
        Call::Publish { session, kind, payload, .. } => protocol::decode(&payload).map_err(|message| ("invalid", message)).and_then(|payload| {
            relay
                .publish(&document, &SessionId::new(session), &kind, payload)
                .map(|()| Reply::Done)
                .map_err(|error| (protocol::presence_kind(&error), "the presence frame was refused".to_owned()))
        }),
        Call::Snapshot { .. } => relay
            .snapshot(&document)
            .map(|peers| Reply::Presence { peers: peers.iter().map(protocol::presence_out).collect() })
            .map_err(|error| (protocol::presence_kind(&error), "the presence snapshot was refused".to_owned())),
        Call::PresenceLeave { session, .. } => Presence::leave(relay, &document, &SessionId::new(session))
            .map(|()| Reply::Done)
            .map_err(|error| (protocol::presence_kind(&error), "the presence leave was refused".to_owned())),
        Call::Subscribe { session, after, .. } => relay
            .subscribe(&document, &SessionId::new(session), after)
            .map(|(sequence, tail)| Reply::Tail { sequence: sequence.0, entries: tail.iter().map(protocol::entry_out).collect() })
            .map_err(|error| (protocol::error_kind(&error), error.to_string())),
        // The invite contract carries no session, so "only an editor mints" is enforced here:
        // the call names the session it shares from, and the relay reports that session's role.
        Call::Mint { session, access, expires_at_ms, .. } => {
            let session = SessionId::new(session);
            editor(relay, &session, "share this room").and_then(|()| {
                let access = protocol::access_in(&access).map_err(|message| ("invalid", message))?;
                relay
                    .mint(&document, access, expires_at_ms)
                    .map(|(invite, key)| Reply::Minted { invite: protocol::invite_out(&invite), key: key.as_str().to_owned() })
                    .map_err(|error| (protocol::invite_error_kind(&error), error.to_string()))
            })
        }
        Call::Arrive { key, .. } => relay
            .arrive(&InviteKey::new(key))
            .map(|preview| Reply::Previewed { preview: protocol::preview_out(&preview) })
            .map_err(|error| (protocol::invite_error_kind(&error), error.to_string())),
        Call::Open { key, redeemer, .. } => relay
            .open(&InviteKey::new(key), &redeemer)
            .and_then(|outcome| {
                let (replayed, grant) = match outcome {
                    OpenOutcome::Granted(grant) => (false, grant),
                    OpenOutcome::Replayed(grant) => (true, grant),
                };
                // An invite for one document cannot redeem into another: the guest's connection
                // is fixed to the preview's document.
                if grant.document.as_str() != claims.doc {
                    return Err(craft_live::InviteError::Absent);
                }
                opened.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).insert(claims.sid.clone());
                Ok(Reply::Opened { replayed, grant: protocol::grant_out(&grant) })
            })
            .map_err(|error| (protocol::invite_error_kind(&error), error.to_string())),
        Call::Revoke { session, invite, .. } => {
            let session = SessionId::new(session);
            editor(relay, &session, "share this room").and_then(|()| {
                relay.revoke(&InviteId::new(invite)).map(|()| Reply::Done).map_err(|error| (protocol::invite_error_kind(&error), error.to_string()))
            })
        }
        Call::RevokeGrant { session, grant, .. } => {
            let session = SessionId::new(session);
            editor(relay, &session, "share this room").and_then(|()| {
                relay
                    .revoke_grant(&GrantId::new(grant))
                    .map(|()| Reply::Done)
                    .map_err(|error| (protocol::invite_error_kind(&error), error.to_string()))
            })
        }
        // The conversation contract carries no session: a viewer may read, but posting is an
        // editor action, so the transport names the session and the relay reports its role.
        Call::Conversation { .. } => relay
            .conversation_for(&document)
            .map(|conversation| Reply::Conversation { conversation: conversation.map(|id| id.as_str().to_owned()) })
            .map_err(|error| (protocol::conversation_error_kind(&error), error.to_string())),
        Call::ReadConversation { conversation, since, .. } => relay
            .read(&ConversationId::new(conversation), since)
            .map(|messages| Reply::Messages { messages: messages.iter().map(protocol::message_out).collect() })
            .map_err(|error| (protocol::conversation_error_kind(&error), error.to_string())),
        Call::Post { session, conversation, body, .. } => {
            let session = SessionId::new(session);
            editor(relay, &session, "post to this room's conversation").and_then(|()| {
                // The author is the joining display, not the wire: a client cannot post as
                // somebody else, and a guest inherits the display it joined with.
                let author = relay.author_of(&session).unwrap_or_else(|| claims.sub.clone());
                relay
                    .post(&ConversationId::new(conversation), &author, &body)
                    .map(|message| Reply::Posted { message: protocol::message_out(&message) })
                    .map_err(|error| (protocol::conversation_error_kind(&error), error.to_string()))
            })
        }
        // Text is lock-free, but only an editor writes it. The contract carries no session, so
        // the transport names the admitted session and checks its role; a viewer or commenter
        // may read a text but not create or change one.
        Call::CreateText { session, text, .. } => {
            let session = SessionId::new(session);
            editor(relay, &session, "create a text").and_then(|()| {
                relay
                    .create(&document, &TextId::new(text))
                    .map(|_| Reply::Done)
                    .map_err(|error| (protocol::text_error_kind(&error), error.to_string()))
            })
        }
        Call::ApplyText { session, text, operation, .. } => {
            let session = SessionId::new(session);
            editor(relay, &session, "edit a text").and_then(|()| {
                let op = operation.to_op().map_err(|message| ("invalid", message))?;
                let text = TextId::new(text);
                relay
                    .apply(&document, &text, &op)
                    .and_then(|_| relay.text(&document, &text))
                    .map(|resolved| Reply::Text { text: resolved })
                    .map_err(|error| (protocol::text_error_kind(&error), error.to_string()))
            })
        }
        Call::ReadText { text, .. } => relay
            .text(&document, &TextId::new(text))
            .map(|resolved| Reply::Text { text: resolved })
            .map_err(|error| (protocol::text_error_kind(&error), error.to_string())),
    };
    match result {
        Ok(reply) => Response::Ok { id, reply },
        Err((kind, message)) => {
            relay.refused();
            failed(id, kind, &message)
        }
    }
}

/// Whether this session joined as an editor. A viewer or commenter may read the room but not
/// mint or revoke an invite, nor post to its conversation.
fn editor(relay: &LiveRelay, session: &SessionId, what: &str) -> Result<(), (&'static str, String)> {
    match relay.role_of(session) {
        Some(Role::Edit) => Ok(()),
        _ => Err(("read_only", format!("only an editor may {what}"))),
    }
}

fn join(relay: &LiveRelay, claims: &Claims, call: &Call) -> Result<Reply, (&'static str, String)> {
    let (document, mut request) = protocol::join_in(call).map_err(|message| ("invalid", message))?;
    request.role = claims.role;
    let joined = relay.join(&document, &request).map_err(|error| (protocol::error_kind(&error), error.to_string()))?;
    relay.bind(&joined.session, &claims.sid);
    Ok(protocol::joined_out(&joined))
}

fn failed(id: u64, kind: &str, message: &str) -> Response {
    Response::Error { id, kind: kind.to_owned(), message: message.to_owned() }
}

/// Resolve a `ws://host:port/path` target for the client.
pub(crate) fn target(url: &str) -> Result<(String, SocketAddr, String), String> {
    let rest = url.strip_prefix("ws://").ok_or_else(|| "only ws:// is dialed here".to_owned())?;
    let (authority, path) = match rest.split_once('/') {
        Some((authority, path)) => (authority, format!("/{path}")),
        None => (rest, "/".to_owned()),
    };
    let (host, port) = match authority.rsplit_once(':') {
        Some((host, port)) => (host, port.parse::<u16>().map_err(|_| "the port is not a number".to_owned())?),
        None => (authority, 80),
    };
    let addr = (host, port).to_socket_addrs().map_err(|error| error.to_string())?.next().ok_or_else(|| "the host does not resolve".to_owned())?;
    Ok((host.to_owned(), addr, path))
}
