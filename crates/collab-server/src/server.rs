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
use crate::rooms::Rooms;
use crate::wire::{read_frame, read_head, write_frame};

const GUID: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";

pub struct Server {
    addr: SocketAddr,
    shutdown: Arc<AtomicBool>,
}

impl Server {
    /// Bind a loopback listener and serve `relay` until the handle is dropped or shut down. One
    /// relay is one room; a listener that holds several uses [`Server::serve_rooms`].
    pub fn serve(relay: LiveRelay, document: DocumentId, secret: Vec<u8>) -> std::io::Result<Server> {
        let rooms = Rooms::new().with(document.as_str().to_owned(), Arc::new(relay));
        Server::serve_rooms(rooms, secret)
    }

    /// Bind one loopback listener and serve every room in `rooms`. The address and port are shared;
    /// a connection picks its room at the handshake (a path segment) or from its first frame (the
    /// token's document, or the session a resume names), and everything after that stays in that
    /// one room. A room removed from the registry stops taking new connections and probes while
    /// the rooms beside it keep serving.
    pub fn serve_rooms(rooms: Rooms, secret: Vec<u8>) -> std::io::Result<Server> {
        Server::serve_rooms_on(("127.0.0.1", 0), rooms, secret)
    }

    /// Bind the listener on `addr` (a literal host and port, or an address a resolver knows) and
    /// serve every room in `rooms`. The relay binary passes its `--listen` here; an embedder that
    /// wants an ephemeral port keeps [`Server::serve_rooms`].
    pub fn serve_rooms_on(addr: impl ToSocketAddrs, rooms: Rooms, secret: Vec<u8>) -> std::io::Result<Server> {
        let listener = TcpListener::bind(addr)?;
        listener.set_nonblocking(true)?;
        let addr = listener.local_addr()?;
        let shutdown = Arc::new(AtomicBool::new(false));
        let secret = Arc::new(secret);
        // Guest admissions: the stable sid derived from the key and the grant it redeemed, so a
        // reconnect under the same link keeps its admission, an unopened key cannot join, and a
        // revoked grant ends the admission it backed. The room is part of the key: a redemption in
        // one room does not admit a fresh join in another.
        let opened: Arc<Mutex<Admissions>> = Arc::new(Mutex::new(Admissions::default()));
        // Change-set parts held between messages. A set large enough to need them is applied
        // once, when its last part lands, so it takes one version like any other set. The room is
        // part of the key, because two rooms mint session ids from their own counters.
        let pending: Arc<Mutex<Submissions>> = Arc::new(Mutex::new(Submissions::default()));
        // The idle sweep is the listener's job: a connection's end is a socket event, and the
        // registry counts sockets, so only the accept loop can tell that a room has been empty for
        // the TTL a host asked for.
        let idle_ttl = rooms.idle_ttl();
        let flag = shutdown.clone();
        thread::Builder::new().name("gridcraft-collab-server".into()).spawn(move || {
            let mut swept_at = now_ms();
            while !flag.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let (rooms, secret, opened) = (rooms.clone(), secret.clone(), opened.clone());
                        let pending = pending.clone();
                        let _ = thread::Builder::new().name("gridcraft-collab-link".into()).spawn(move || {
                            if let Ok(probe) = stream.try_clone()
                                && let Ok((claims, fixed)) = handshake(probe, &rooms, &secret)
                            {
                                links(stream, &rooms, fixed.as_deref(), &claims, &opened, &pending);
                            }
                        });
                    }
                    Err(error) if error.kind() == ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(20));
                        if let Some(ttl) = idle_ttl {
                            let now = now_ms();
                            let period = (ttl / 4).clamp(50, 5_000);
                            if now.saturating_sub(swept_at) >= period {
                                swept_at = now;
                                rooms.reap(now, ttl);
                            }
                        }
                    }
                    Err(_) => break,
                }
            }
        })?;
        Ok(Server { addr, shutdown })
    }

    pub fn url(&self) -> String {
        format!("ws://{}/", self.addr)
    }

    /// The URL a client dials to join `room` on this listener.
    pub fn room_url(&self, room: &str) -> String {
        format!("ws://{}/room/{room}", self.addr)
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::Relaxed);
    }
}

/// Read the request head, answer a health probe, verify the token and fix the room the connection
/// will use. A path segment (`/room/<id>` or `/<id>`) names the room up front and must agree with
/// the token's document; with no path the room is left open for the first frame to select, and the
/// token's document is what a stateless cabinet token uses. A guest is an invite key, not a JWT, so
/// it must name its room in the path. Returns the claims and the path-selected room, if there was
/// one.
fn handshake(mut stream: TcpStream, rooms: &Rooms, secret: &[u8]) -> Result<(Claims, Option<String>), ()> {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
    let head = read_head(&mut stream).map_err(|_| ())?;
    let mut lines = head.lines();
    let request = lines.next().ok_or(())?;
    let mut parts = request.split_whitespace();
    let (Some(method), Some(target), Some(_)) = (parts.next(), parts.next(), parts.next()) else { return Err(()) };
    // The health surface is a plain GET, not an upgrade: answer it and close, so a probe costs no
    // token and never becomes a session. The rooms are read only when the route matches, so an
    // upgrade does not take every relay's lock for a snapshot nobody asked for.
    if crate::health::serves_any(target)
        && let Some(reply) = crate::health::answer_rooms(&rooms.health(), method, target)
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
    // A path-selected room is the document the token must name. With one room and no path, that
    // room is the document too, so a token for another document is refused exactly as before.
    // With several rooms and no path, the token's own document is verified and the first frame
    // picks the room (its document, or the session it resumes).
    let fixed = crate::rooms::room_of(target);
    let single = if rooms.len() == 1 { rooms.ids().into_iter().next() } else { None };
    let document = match &fixed {
        Some(id) => id.clone(),
        None => single.clone().unwrap_or_else(|| auth::document_of(&token).unwrap_or_default()),
    };
    let claims = match auth::verify(&token, secret, now_seconds(), &document) {
        Ok(claims) => claims,
        // A token that is not a cabinet JWT may be an invite key: a guest presents the link
        // itself, with no account. The preview fixes the document; with a path the key must match
        // that room, and with no path (one room, or a dozen) the room whose preview it is admits it.
        Err(_) => {
            let Some(claims) = guest_claims_in(rooms, &token, fixed.as_deref().or(single.as_deref())) else {
                let _ = write_head(&mut stream, "HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                return Err(());
            };
            claims
        }
    };
    // A path and a token that name different documents would let one connection straddle two
    // rooms; refuse it instead of picking one. A path to a room this listener does not serve is a
    // 404 before any upgrade.
    if let Some(id) = &fixed {
        if id != &claims.doc {
            let _ = write_head(&mut stream, "HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
            return Err(());
        }
        if rooms.get(id).is_none() {
            let _ = write_head(&mut stream, "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
            return Err(());
        }
    }
    let accept = STANDARD.encode(Sha1::digest(format!("{key}{GUID}").as_bytes()));
    let response = format!("HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n");
    write_head(&mut stream, &response).map_err(|_| ())?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(120)));
    Ok((claims, fixed))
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

/// Resolve an invite key against the room that holds it. With `only` set (a path, or the one room
/// of a single-room listener) that room is tried; otherwise every room is previewed — a preview
/// consumes nothing — and the first whose document the key names admits the guest.
fn guest_claims_in(rooms: &Rooms, key: &str, only: Option<&str>) -> Option<Claims> {
    let candidates = match only {
        Some(document) => vec![document.to_owned()],
        None => rooms.ids(),
    };
    for document in candidates {
        let Some(relay) = rooms.get(&document) else { continue };
        if let Some(claims) = guest_claims(&relay, key, &document) {
            return Some(claims);
        }
    }
    None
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

/// Milliseconds since the epoch for the idle sweep. The socket server is native-only, so the wasm
/// build has no clock either; an embedder on wasm runs its own sweep.
#[cfg(not(target_arch = "wasm32"))]
#[allow(clippy::disallowed_methods, reason = "the socket server is native-only; the idle sweep needs the wall clock")]
fn now_ms() -> u64 {
    web_time::SystemTime::now().duration_since(UNIX_EPOCH).map(|elapsed| u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)).unwrap_or(0)
}

#[cfg(target_arch = "wasm32")]
fn now_ms() -> u64 {
    0
}

/// The transport's own record of guest admissions. The contract's `Invites` carries no session, so
/// "who may join" is decided here, and remembering the grant a guest sid redeemed is what lets
/// `revoke_grant` end that admission instead of only refusing the next `open`.
#[derive(Default)]
struct Admissions {
    /// The grant a guest sid was admitted under, per room.
    granted: BTreeMap<(String, String), String>,
    /// Guest sids whose grant was revoked after it was redeemed, per room.
    revoked: BTreeSet<(String, String)>,
}

impl Admissions {
    /// Record that this guest sid redeemed `grant`; a fresh redemption clears an older refusal.
    fn admit(&mut self, room: &str, sid: &str, grant: &str) {
        let key = (room.to_owned(), sid.to_owned());
        self.revoked.remove(&key);
        self.granted.insert(key, grant.to_owned());
    }

    /// Whether this guest sid redeemed an invite in this room at all.
    fn admits(&self, room: &str, sid: &str) -> bool {
        self.granted.contains_key(&(room.to_owned(), sid.to_owned()))
    }

    /// Whether the grant this sid rests on has since been revoked.
    fn is_revoked(&self, room: &str, sid: &str) -> bool {
        self.revoked.contains(&(room.to_owned(), sid.to_owned()))
    }

    /// End every admission in `room` that rests on `grant` and remember the refusal, so a reconnect
    /// under the same key is told the grant is gone rather than asked to open the invite again. The
    /// grant counter restarts per room, so the room stays part of the key.
    fn revoke(&mut self, room: &str, grant: &str) {
        let ended: Vec<(String, String)> =
            self.granted.iter().filter(|(key, held)| key.0 == room && held.as_str() == grant).map(|(key, _)| key.clone()).collect();
        for key in ended {
            self.granted.remove(&key);
            let sid = key.1;
            self.revoked.insert((room.to_owned(), sid));
        }
    }
}

fn links(mut stream: TcpStream, rooms: &Rooms, fixed: Option<&str>, claims: &Claims, opened: &Mutex<Admissions>, pending: &Mutex<Submissions>) {
    // The room is fixed by the path at the handshake, or by the first frame here. Once fixed it
    // never changes for this connection, so a later call cannot reach a neighbour.
    let mut room: Option<(String, Arc<LiveRelay>)> = fixed.and_then(|id| rooms.get(id).map(|relay| (id.to_owned(), relay)));
    if let Some((document, _)) = &room {
        rooms.attach(document);
    }
    loop {
        match read_frame(&mut stream, true) {
            Ok(Some((0x1 | 0x2, payload))) => {
                let Ok(text) = std::str::from_utf8(&payload) else { break };
                let Ok(request) = serde_json::from_str::<Request>(text) else { break };
                let mut broken = false;
                for response in expand(dispatch_rooms(rooms, &mut room, claims, request, opened, pending)) {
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
    if let Some((document, _)) = &room {
        // The socket is gone; the idle clock starts at the moment the room became empty. The
        // admitted session stays, so a reconnect still resumes it inside the TTL.
        rooms.detach(document, now_ms());
    }
}

/// Route one request to its room, selecting the room on the first frame when the path named none.
/// Selection prefers the token's own document, then the session a resume names (it is unforgeable
/// and bound to this connection's `sid`), then the document the call itself names. After a room is
/// chosen, a call for another document is a named `wrong_doc` refusal, not a hop.
fn dispatch_rooms(
    rooms: &Rooms,
    room: &mut Option<(String, Arc<LiveRelay>)>,
    claims: &Claims,
    request: Request,
    opened: &Mutex<Admissions>,
    pending: &Mutex<Submissions>,
) -> Response {
    let id = request.id;
    if let Some(document) = request.call.document()
        && let Some((held, _)) = &*room
        && document != held
    {
        return failed(id, "wrong_doc", "the request is for another document");
    }
    let (room_id, relay) = match &*room {
        Some((held, relay)) => (held.clone(), relay.clone()),
        None => match resolve_room(rooms, claims, &request) {
            Some(selected) => {
                // The connection is bound to this room for its life; the registry counts it so the
                // idle sweep cannot unload a room a client is still reading.
                rooms.attach(&selected.0);
                *room = Some(selected.clone());
                selected
            }
            None => {
                return failed(id, "wrong_doc", "no room on this listener serves this document");
            }
        },
    };
    dispatch(&relay, &room_id, claims, request, opened, pending)
}

/// The room a connection's first frame points at when the path named none: the token's own
/// document when this listener serves it, else the one room that admits the session the frame
/// resumes (the session is bound to this connection's `sid`, so it is unforgeable). Two rooms
/// admitting the same session is ambiguity, and ambiguity is a refusal; a plain document on the
/// wire never selects a room, so a token scoped to one document cannot reach another.
fn resolve_room(rooms: &Rooms, claims: &Claims, request: &Request) -> Option<(String, Arc<LiveRelay>)> {
    if let Some(relay) = rooms.get(&claims.doc) {
        return Some((claims.doc.clone(), relay));
    }
    let session = resumed_session(&request.call)?;
    let session = SessionId::new(session.to_owned());
    let mut found: Option<(String, Arc<LiveRelay>)> = None;
    for id in rooms.ids() {
        if let Some(relay) = rooms.get(&id)
            && relay.admits(&session, &claims.sid)
        {
            if found.is_some() {
                return None;
            }
            found = Some((id, relay));
        }
    }
    found
}

/// The session a `Join` would resume, if the call resumes one.
fn resumed_session(call: &Call) -> Option<&str> {
    match call {
        Call::Join { resume: Resume::Session { session }, .. } => Some(session),
        _ => None,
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

/// Change-set parts held between messages, keyed by the admitted session and the client's
/// submission name. A finished set is not remembered here: the relay keeps the name with the set
/// it landed on, durably, so a retry after a lost reply — or after a restart — answers the same
/// version instead of applying the set a second time.
#[derive(Default)]
struct Submissions {
    open: BTreeMap<(String, String, String), changes::Assembler>,
}

/// One part as a client names it, gathered from the call so the collector keeps a short signature.
struct PartSubmission {
    room: String,
    session: SessionId,
    change: String,
    index: u32,
    total: u32,
    payload: String,
}

/// Collect one part of a change set and apply the whole set once the last part lands. The replica
/// sees one command, so an oversized set takes one version whether it travelled in one message or
/// in five, and a lost part only leaves the set incomplete: no version moves until it is whole. A
/// name the room already landed answers its version before any part is buffered, so a retry after
/// a restart costs no assembly and moves no version.
fn submit_part(
    relay: &LiveRelay,
    document: &DocumentId,
    sid: &str,
    pending: &Mutex<Submissions>,
    part: PartSubmission,
) -> Result<Reply, (&'static str, String)> {
    let PartSubmission { room, session, change, index, total, payload } = part;
    let session = &session;
    // A part above the part limit, or a set above the submission budget, is refused by name: the
    // sender keeps its connection and reads why, instead of the socket dying mid-frame.
    let slice = protocol::decode(&payload).map_err(|message| ("invalid", message))?;
    if slice.len() > changes::MAX_PART_BYTES {
        return Err(("too_large", format!("a change-set part is {} bytes, above the {} byte part limit", slice.len(), changes::MAX_PART_BYTES)));
    }
    let key = (room, session.as_str().to_owned(), change.clone());
    if let Some(sequence) = relay.landed(sid, &change) {
        return Ok(Reply::Part { change, index, total, sequence: Some(sequence) });
    }
    let step = {
        let mut held = pending.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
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
            // The name rides into the set's own record, so the flush that makes the version
            // durable is the one that makes a later retry under it a no-op.
            match relay.submit_named(document, session, body, Some(&change)) {
                Ok(sequence) => {
                    let mut held = pending.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                    held.open.remove(&key);
                    Ok(Reply::Part { change, index, total, sequence: Some(sequence.0) })
                }
                // The buffer stays whole, so a repeat of the last part retries the apply. The
                // usual refusal is a lock the caller has not taken yet, and it moved no version.
                Err(error) => Err((protocol::error_kind(&error), error.to_string())),
            }
        }
    }
}

fn dispatch(relay: &LiveRelay, room: &str, claims: &Claims, request: Request, opened: &Mutex<Admissions>, pending: &Mutex<Submissions>) -> Response {
    let id = request.id;
    if let Some(document) = request.call.document()
        && document != room
    {
        relay.refused();
        return failed(id, "wrong_doc", "the request is for another document");
    }
    let document = DocumentId::new(room.to_owned());
    // A guest presents a capability, not an account: it may preview and redeem at once, but a
    // fresh join waits for the redemption to record the grant. The admission is keyed by the
    // stable guest sid, so a reconnect after a dropped socket keeps it. Revoking the grant ends
    // the admission, and the refusal names the grant before any session lookup: a socket this
    // guest already holds learns why it lost the room instead of "this session belongs to another
    // connection". Leaving stays open, so the seat can still be given back.
    if claims.is_guest() {
        let revoked = opened.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).is_revoked(room, &claims.sid);
        let held = request.call.session().is_some() && !matches!(&request.call, Call::Leave { .. });
        if revoked && (matches!(&request.call, Call::Join { .. }) || held) {
            relay.refused();
            return failed(id, "revoked", "the invite's grant was revoked");
        }
    }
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
    if claims.is_guest() {
        let admitted = opened.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).admits(room, &claims.sid);
        if matches!(&request.call, Call::Join { resume: Resume::New, .. }) && !admitted {
            relay.refused();
            return failed(id, "forbidden", "open the invite before joining a fresh session");
        }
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
            editor(relay, &session, "send a change set").and_then(|()| {
                submit_part(relay, &document, &claims.sid, pending, PartSubmission { room: room.to_owned(), session, change, index, total, payload })
            })
        }
        Call::Leave { session, .. } => {
            // A session that leaves drops the parts it had not finished: they were never
            // applied, so nothing is lost and the memory goes back.
            let done = Session::leave(relay, &document, &SessionId::new(session.clone()));
            if done.is_ok() {
                pending
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .open
                    .retain(|(owner_room, owner, _), _| owner_room != room || owner != &session);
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
                if grant.document.as_str() != room {
                    return Err(craft_live::InviteError::Absent);
                }
                opened.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).admit(room, &claims.sid, grant.id.as_str());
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
                    .revoke_grant(&GrantId::new(grant.clone()))
                    .map(|()| {
                        // The relay stopped honouring the grant; the transport stops admitting the
                        // guest sid that redeemed it, so a reconnect under the same key is refused.
                        opened.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).revoke(room, &grant);
                        Reply::Done
                    })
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

#[cfg(test)]
mod tests {
    use super::Admissions;

    #[test]
    fn a_revoked_grant_ends_the_admission_it_backed_and_only_in_its_room() {
        let mut admissions = Admissions::default();
        admissions.admit("book", "sid-a", "grant-0");
        admissions.admit("deck", "sid-b", "grant-0");
        assert!(admissions.admits("book", "sid-a"), "a redeemed key admits its sid");
        assert!(!admissions.is_revoked("book", "sid-a"), "nothing is revoked yet");

        admissions.revoke("book", "grant-0");
        assert!(!admissions.admits("book", "sid-a"), "the revoked grant's admission is gone");
        assert!(admissions.is_revoked("book", "sid-a"), "a reconnect is told the grant is revoked");
        assert!(admissions.admits("deck", "sid-b"), "the grant counter restarts per room, so the neighbour keeps its grant");

        admissions.admit("book", "sid-a", "grant-1");
        assert!(admissions.admits("book", "sid-a"), "a fresh redemption admits the sid again");
        assert!(!admissions.is_revoked("book", "sid-a"), "and clears the older refusal");
    }
}
