use craft_live::{Body, DocumentId, Join, JoinRequest, Role, Sequence, Session};
use gridcraft_collab_adapter::{CellInput, Op, Replica, SheetKey};
use gridcraft_collab_server::{Claims, LiveRelay, RemoteSession, Server, auth, command_tail};
use gridcraft_core::{CellRef, Value};

const SECRET: &[u8] = b"gridcraft-test-secret";

fn token(sub: &str, document: &str, role: Role, sid: &str) -> String {
    auth::sign(&Claims { sub: sub.into(), app: auth::APP.into(), doc: document.into(), role, sid: sid.into(), exp: u64::MAX }, SECRET)
        .expect("the token signs")
}

fn start(document: &str) -> (Server, DocumentId) {
    start_with_journal(document, 100)
}

fn start_with_journal(document: &str, max_journal: usize) -> (Server, DocumentId) {
    let document = DocumentId::new(document);
    let relay = LiveRelay::new(document.clone(), max_journal);
    let server = Server::serve(relay, document.clone(), SECRET.to_vec()).expect("the relay binds");
    (server, document)
}

fn join(client: &RemoteSession, document: &DocumentId, display: &str, resume: Join) -> (craft_live::SessionId, Vec<craft_live::Entry>) {
    let joined =
        Session::join(client, document, &JoinRequest { display: display.into(), role: Role::Edit, resume }).expect("the relay admits the session");
    (joined.session, joined.tail)
}

fn write(replica: &mut Replica, client: &RemoteSession, document: &DocumentId, session: &craft_live::SessionId, actor: &str, at: &str, input: &str) {
    let at = CellRef::parse(at).expect("a cell address");
    replica
        .submit(client, document, session, actor, vec![Op::Cell { sheet: SheetKey(0), at, input: CellInput::Auto(input.into()) }])
        .expect("the relay sequences the set");
}

#[test]
fn two_clients_converge_over_the_transport() {
    let (server, document) = start("book");
    let ann = RemoteSession::connect(&server.url(), &token("ann", "book", Role::Edit, "s-ann"), document.clone()).expect("ann connects");
    let (ann_session, _) = join(&ann, &document, "ann", Join::New);
    let mut ann_replica = Replica::blank("ann", Role::Edit);
    write(&mut ann_replica, &ann, &document, &ann_session, "ann", "A1", "1");
    assert_eq!(ann_replica.version(), 1);

    let bob = RemoteSession::connect(&server.url(), &token("bob", "book", Role::Edit, "s-bob"), document.clone()).expect("bob connects");
    let (bob_session, tail) = join(&bob, &document, "bob", Join::After(Sequence(0)));
    let mut bob_replica = Replica::blank("bob", Role::Edit);
    bob_replica.apply_entries(&command_tail(&tail)).expect("bob applies the tail");
    assert_eq!(bob_replica.version(), 1);
    assert_eq!(bob_replica.value(SheetKey(0), "A1"), Some(Value::Number(1.0)), "ann's cell reached bob");

    write(&mut bob_replica, &bob, &document, &bob_session, "bob", "B1", "=A1*2");
    assert_eq!(bob_replica.version(), 2);
    let (_, tail) = join(&ann, &document, "ann", Join::After(Sequence(1)));
    ann_replica.apply_entries(&command_tail(&tail)).expect("ann applies bob's tail");
    assert_eq!(ann_replica.version(), 2);
    assert_eq!(ann_replica.value(SheetKey(0), "B1"), Some(Value::Number(2.0)), "bob's formula reached ann");
}

#[test]
fn a_reconnect_replays_the_tail_without_applying_it_twice() {
    let (server, document) = start("book");
    let ann = RemoteSession::connect(&server.url(), &token("ann", "book", Role::Edit, "s-ann"), document.clone()).expect("ann connects");
    let (session, _) = join(&ann, &document, "ann", Join::New);
    let mut replica = Replica::blank("ann", Role::Edit);
    write(&mut replica, &ann, &document, &session, "ann", "A1", "1");

    let (_, tail) = join(&ann, &document, "ann", Join::After(Sequence(0)));
    replica.apply_entries(&command_tail(&tail)).expect("the poll applies the set");
    assert_eq!(replica.version(), 1);

    ann.reconnect().expect("the socket dials again");
    let (_, replay) = join(&ann, &document, "ann", Join::Session(session.clone()));
    let applied = replica.apply_entries(&command_tail(&replay)).expect("a replay is not a gap");
    assert!(applied.iter().all(|step| step.duplicate), "the relay re-hands a set the replica already applied");
    assert_eq!(replica.version(), 1, "a replay never moves the version");

    let (_, empty) = join(&ann, &document, "ann", Join::Session(session));
    assert!(empty.is_empty(), "the resume acknowledged the tail it handed out");
}

#[test]
fn a_compacted_journal_catches_a_lagging_client_up_without_moving_versions() {
    // A journal of two: after three writes the relay has compacted version 1 away.
    let (server, document) = start_with_journal("book", 2);
    let ann = RemoteSession::connect(&server.url(), &token("ann", "book", Role::Edit, "s-ann"), document.clone()).expect("ann connects");
    let (ann_session, _) = join(&ann, &document, "ann", Join::New);
    let mut ann_replica = Replica::blank("ann", Role::Edit);
    write(&mut ann_replica, &ann, &document, &ann_session, "ann", "A1", "1");
    write(&mut ann_replica, &ann, &document, &ann_session, "ann", "B1", "2");
    write(&mut ann_replica, &ann, &document, &ann_session, "ann", "C1", "3");
    assert_eq!(ann_replica.version(), 3, "compaction does not renumber the room");

    // A client at 0 is below the compaction point: it receives a snapshot, then the tail.
    let bob = RemoteSession::connect(&server.url(), &token("bob", "book", Role::Edit, "s-bob"), document.clone()).expect("bob connects");
    let (_, tail) = join(&bob, &document, "bob", Join::After(Sequence(0)));
    assert!(matches!(tail.first().map(|entry| &entry.body), Some(Body::Frame(_))), "a snapshot leads the tail");
    let mut bob_replica = Replica::blank("bob", Role::Edit);
    bob_replica.apply_entries(&command_tail(&tail)).expect("the snapshot and the tail apply");
    assert_eq!(bob_replica.version(), 3, "the snapshot carries the compaction version, the sets keep theirs");
    for (at, value) in [("A1", 1.0), ("B1", 2.0), ("C1", 3.0)] {
        assert_eq!(bob_replica.value(SheetKey(0), at), Some(Value::Number(value)), "{at} survived compaction");
    }

    // A client inside the journal gets only the missing sets, with no snapshot and no renumber.
    let (_, inside) = join(&ann, &document, "ann", Join::After(Sequence(1)));
    assert!(inside.iter().all(|entry| matches!(entry.body, Body::Frame(_))));
    assert_eq!(inside.iter().map(|entry| entry.sequence.0).collect::<Vec<_>>(), vec![2, 3]);
}

#[test]
fn a_missing_or_broken_token_is_refused() {
    let (server, document) = start("book");
    assert!(RemoteSession::connect(&server.url(), "", document.clone()).is_err(), "no bearer token");
    assert!(RemoteSession::connect(&server.url(), "not.a.token", document.clone()).is_err(), "a malformed token");
    let wrong_secret = auth::sign(
        &Claims { sub: "ann".into(), app: auth::APP.into(), doc: "book".into(), role: Role::Edit, sid: "s".into(), exp: u64::MAX },
        b"another secret",
    )
    .expect("the token signs");
    assert!(RemoteSession::connect(&server.url(), &wrong_secret, document.clone()).is_err(), "a foreign signature");
    let wrong_doc = token("ann", "other", Role::Edit, "s-ann");
    assert!(RemoteSession::connect(&server.url(), &wrong_doc, document).is_err(), "a token for another document");
}
