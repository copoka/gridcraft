//! One listener, several rooms: real sessions over the transport, read where the registry lives.

use std::io::{Read as _, Write as _};
use std::net::TcpStream;
use std::sync::Arc;

use craft_live::{Access, DocumentId, Invites, Join, JoinRequest, Role, Session};
use gridcraft_collab_adapter::{CellInput, Op, Replica, SheetKey};
use gridcraft_collab_server::{ClientError, LiveRelay, RemoteSession, Rooms, Server};
use gridcraft_core::CellRef;
use serde_json::Value;

use super::{SECRET, join, token, write};

/// A listener over `documents` and the registry behind it, so a case can take a room away.
fn registry(documents: &[&str]) -> (Server, Rooms) {
    let rooms = Rooms::new();
    for document in documents {
        rooms.insert(*document, Arc::new(LiveRelay::new(DocumentId::new(*document), 100)));
    }
    let server = Server::serve_rooms(rooms.clone(), SECRET.to_vec()).expect("the listener binds");
    (server, rooms)
}

/// One plain HTTP GET against the listener, returning the status and body apart.
fn probe(server: &Server, target: &str) -> (u16, String) {
    let authority = server.url().trim_start_matches("ws://").trim_end_matches('/').to_owned();
    let mut stream = TcpStream::connect(&authority).expect("the listener answers");
    write!(stream, "GET {target} HTTP/1.1\r\nHost: {authority}\r\nConnection: close\r\n\r\n").expect("the probe is sent");
    let mut response = String::new();
    stream.read_to_string(&mut response).expect("the answer is read");
    let (head, body) = response.split_once("\r\n\r\n").expect("a head and a body");
    let status = head.lines().next().and_then(|line| line.split_whitespace().nth(1)).and_then(|code| code.parse().ok()).expect("a status code");
    (status, body.to_owned())
}

fn health_at(server: &Server, target: &str) -> Value {
    let (status, body) = probe(server, target);
    assert!(matches!(status, 200 | 503), "a health probe answers 200 or 503: {status}");
    serde_json::from_str(&body).expect("the health body is JSON")
}

fn connect(server: &Server, room: &str, user: &str, role: Role, sid: &str) -> RemoteSession {
    let document = DocumentId::new(room);
    RemoteSession::connect(&server.room_url(room), &token(user, room, role, sid), document).expect("the room admits the session")
}

/// Two documents share one address and port. A write lands in its own room's journal and nowhere
/// else: each room reports one version, and the aggregate names both.
#[test]
fn two_rooms_share_one_listener_and_keep_their_own_documents() {
    let (server, _rooms) = registry(&["book-a", "book-b"]);
    let (a, b) = (DocumentId::new("book-a"), DocumentId::new("book-b"));

    let ann = connect(&server, "book-a", "ann", Role::Edit, "s-ann");
    let (ann_session, _) = join(&ann, &a, "ann", Join::New);
    let mut ann_replica = Replica::blank("ann", Role::Edit);
    write(&mut ann_replica, &ann, &a, &ann_session, "ann", "A1", "1");

    let bob = connect(&server, "book-b", "bob", Role::Edit, "s-bob");
    let (bob_session, _) = join(&bob, &b, "bob", Join::New);
    let mut bob_replica = Replica::blank("bob", Role::Edit);
    write(&mut bob_replica, &bob, &b, &bob_session, "bob", "A1", "2");

    assert_eq!(health_at(&server, "/healthz/book-a")["clients"], 1);
    assert_eq!(health_at(&server, "/healthz/book-a")["journal"]["head"], 1, "its own set, not its neighbour's");
    assert_eq!(health_at(&server, "/healthz/book-b")["journal"]["head"], 1);

    let all = health_at(&server, "/healthz");
    assert_eq!(all["rooms"], 2);
    assert_eq!(all["clients"], 2);
    assert_eq!(all["room"]["book-a"]["journal"]["head"], 1);
    assert_eq!(all["room"]["book-b"]["journal"]["head"], 1);

    let (status, metrics) = probe(&server, "/metrics");
    assert_eq!(status, 200);
    assert!(metrics.contains("gridcraft_relay_rooms 2"), "{metrics}");
    assert!(metrics.contains("gridcraft_relay_room_clients{room=\"book-a\"} 1"), "{metrics}");
    assert!(metrics.contains("gridcraft_relay_room_clients{room=\"book-b\"} 1"), "{metrics}");
}

/// A connection to the bare address has no path to name its room. The token's document picks it;
/// when the token is a tenant, the session its first frame resumes picks it instead.
#[test]
fn a_first_frame_with_no_path_picks_the_room() {
    let (server, _rooms) = registry(&["book-a", "book-b"]);
    let (a, b) = (DocumentId::new("book-a"), DocumentId::new("book-b"));

    let bob = RemoteSession::connect(&server.url(), &token("bob", "book-b", Role::Edit, "s-bob"), b.clone()).expect("the token's room admits it");
    join(&bob, &b, "bob", Join::New);

    let ann = connect(&server, "book-a", "ann", Role::Edit, "s-ann");
    let (ann_session, _) = join(&ann, &a, "ann", Join::New);
    let tenant = RemoteSession::connect(&server.url(), &token("ann", "tenant", Role::Edit, "s-ann"), a.clone()).expect("the tenant token connects");
    let resumed = Session::join(&tenant, &a, &JoinRequest { display: "ann".into(), role: Role::Edit, resume: Join::Session(ann_session.clone()) })
        .expect("the session selects its room");
    assert_eq!(resumed.session.as_str(), ann_session.as_str());
    assert!(resumed.resumed, "a resumed join says so");
}

/// A dropped socket reconnects to the same room and resumes from the version it last acknowledged.
#[test]
fn a_reconnect_resumes_the_room_and_its_tail() {
    let (server, _rooms) = registry(&["book-a"]);
    let a = DocumentId::new("book-a");
    let ann = connect(&server, "book-a", "ann", Role::Edit, "s-ann");
    let (session, _) = join(&ann, &a, "ann", Join::New);
    let mut replica = Replica::blank("ann", Role::Edit);
    write(&mut replica, &ann, &a, &session, "ann", "A1", "1");

    ann.reconnect().expect("the socket reopens");
    let (resumed, tail) = join(&ann, &a, "ann", Join::Session(session.clone()));
    assert_eq!(resumed.as_str(), session.as_str());
    assert_eq!(tail.len(), 1, "the tail after the acknowledged version");
    assert_eq!(health_at(&server, "/healthz/book-a")["journal"]["head"], 1, "the reconnect added no version");
}

/// A room that no socket has held for the TTL is unloaded while its neighbour, held by a client,
/// keeps serving and writing: the idle sweep measures connections, not admitted sessions, so a
/// reconnect inside the TTL still resumes.
#[test]
fn an_idle_room_is_unloaded_and_a_held_room_is_not() {
    let rooms = Rooms::new();
    for document in ["book-a", "book-b"] {
        rooms.insert(document, Arc::new(LiveRelay::new(DocumentId::new(document), 100)));
    }
    let server = Server::serve_rooms(rooms.clone(), SECRET.to_vec()).expect("the listener binds");
    let a = DocumentId::new("book-a");
    let ann = connect(&server, "book-a", "ann", Role::Edit, "s-ann");
    let (session, _) = join(&ann, &a, "ann", Join::New);
    assert_eq!(rooms.active("book-a"), 1, "the listener counts the connection against its room");
    assert_eq!(rooms.active("book-b"), 0);

    assert!(rooms.reap(10_000, 30_000).is_empty(), "a room seen empty for the first time only starts its clock");
    assert_eq!(rooms.reap(40_000, 30_000), vec!["book-b".to_owned()], "only the room no socket holds is unloaded");
    assert_eq!(probe(&server, "/healthz/book-b").0, 404, "the unloaded room has no health");
    assert_eq!(health_at(&server, "/healthz")["rooms"], 1, "the listener names the room it still serves");

    let mut replica = Replica::blank("ann", Role::Edit);
    write(&mut replica, &ann, &a, &session, "ann", "A1", "1");
    assert_eq!(health_at(&server, "/healthz/book-a")["journal"]["head"], 1, "the held room still takes writes");
}

/// A viewer in one room is a viewer there only: the same account edits the neighbour, and the room
/// where it reads never moves. A token for one document cannot open another room's path.
#[test]
fn a_viewer_in_one_room_holds_no_role_in_the_other() {
    let (server, _rooms) = registry(&["book-a", "book-b"]);
    let (a, b) = (DocumentId::new("book-a"), DocumentId::new("book-b"));

    let viewer = connect(&server, "book-a", "vic", Role::View, "s-vic");
    let (viewer_session, _) = join(&viewer, &a, "vic", Join::New);
    let mut read_only = Replica::blank("vic", Role::View);
    let cell = vec![Op::Cell { sheet: SheetKey(0), at: CellRef::parse("A1").expect("a cell address"), input: CellInput::Auto("1".into()) }];
    assert!(read_only.submit(&viewer, &a, &viewer_session, "vic", cell).is_err(), "a viewer cannot write");

    let editor = connect(&server, "book-b", "vic", Role::Edit, "s-vic");
    let (editor_session, _) = join(&editor, &b, "vic", Join::New);
    let mut writes = Replica::blank("vic", Role::Edit);
    write(&mut writes, &editor, &b, &editor_session, "vic", "A1", "1");

    assert_eq!(health_at(&server, "/healthz/book-a")["journal"]["head"], 0, "the viewer's room did not move");
    assert_eq!(health_at(&server, "/healthz/book-b")["journal"]["head"], 1, "the editor's room took the set");

    let crossed = RemoteSession::connect(&server.room_url("book-b"), &token("vic", "book-a", Role::Edit, "s-vic"), b.clone());
    assert!(matches!(crossed, Err(ClientError::Auth)), "the token names book-a, the path names book-b");
}

/// A key is a capability for the room that minted it and nothing else: the guest names its room in
/// the path, and the neighbour on the same address and port refuses the same key at the handshake.
#[test]
fn a_key_from_another_room_is_refused_on_a_fixed_path() {
    let (server, _rooms) = registry(&["book-a", "book-b"]);
    let a = DocumentId::new("book-a");
    let ann = connect(&server, "book-a", "ann", Role::Edit, "s-ann");
    let _ = join(&ann, &a, "ann", Join::New);
    let (_, key) = Invites::mint(&ann, &a, Access::Edit, None).expect("the editor mints");

    let (_, preview) = RemoteSession::connect_guest(&server.room_url("book-a"), key.as_str()).expect("the key admits its own room");
    assert_eq!(preview.document, a, "the preview names the room the key was minted in");
    assert!(preview.redeemable, "the preview does not spend the key");

    let crossing = RemoteSession::connect_guest(&server.room_url("book-b"), key.as_str());
    assert!(matches!(crossing, Err(ClientError::Auth)), "the neighbour refuses a key that is not its own");
}

/// Taking one room out of the registry stops new connections and probes for it; the neighbour keeps
/// its session, its journal and its health.
#[test]
fn removing_a_room_leaves_its_neighbour_serving() {
    let (server, rooms) = registry(&["book-a", "book-b"]);
    let (a, b) = (DocumentId::new("book-a"), DocumentId::new("book-b"));

    let ann = connect(&server, "book-a", "ann", Role::Edit, "s-ann");
    let (ann_session, _) = join(&ann, &a, "ann", Join::New);
    let mut ann_replica = Replica::blank("ann", Role::Edit);
    write(&mut ann_replica, &ann, &a, &ann_session, "ann", "A1", "1");

    let bob = connect(&server, "book-b", "bob", Role::Edit, "s-bob");
    let (bob_session, _) = join(&bob, &b, "bob", Join::New);
    let mut bob_replica = Replica::blank("bob", Role::Edit);
    write(&mut bob_replica, &bob, &b, &bob_session, "bob", "A1", "2");

    rooms.remove("book-a");
    assert_eq!(health_at(&server, "/healthz")["rooms"], 1, "the listener names the room it still serves");
    assert_eq!(probe(&server, "/healthz/book-a").0, 404, "the removed room has no health");
    assert_eq!(health_at(&server, "/healthz/book-b")["journal"]["head"], 1, "the neighbour is untouched");
    assert!(
        RemoteSession::connect(&server.room_url("book-a"), &token("cat", "book-a", Role::Edit, "s-cat"), a.clone()).is_err(),
        "no new connection joins the removed room"
    );

    write(&mut bob_replica, &bob, &b, &bob_session, "bob", "B1", "3");
    assert_eq!(health_at(&server, "/healthz/book-b")["journal"]["head"], 2, "the neighbour's session still writes");
}
