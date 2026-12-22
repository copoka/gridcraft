use craft_live::{
    Access, Body, ConversationError, Conversations, DocumentId, GrantId, InviteError, InviteId, InviteKey, Invites, Join, JoinRequest, OpenOutcome,
    ReplicaId, Role, Scope, Sequence, Session, SessionError, TextError, Texts,
};
use gridcraft_collab_adapter::{
    Axis, CHANGE_SCOPE, CellInput, ChangeSet, Op, Origin, Proposal, Replica, SheetKey, Snapshot, SubmitError, TextDraft, cell_text_id,
};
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

/// A relay whose snapshots split at `part` bytes, so a small workbook exercises the multi-frame
/// path a room above one frame takes.
fn start_with_part(document: &str, max_journal: usize, part: usize) -> (Server, DocumentId) {
    let document = DocumentId::new(document);
    let relay = LiveRelay::with_snapshot_part(document.clone(), max_journal, part);
    let server = Server::serve(relay, document.clone(), SECRET.to_vec()).expect("the relay binds");
    (server, document)
}

/// A relay whose snapshots and change sets split at their own sizes: a small workbook then walks
/// the same split-and-assemble paths a set carrying a whole document image takes.
fn start_with_sizes(document: &str, max_journal: usize, snapshot_part: usize, change_part: usize) -> (Server, DocumentId) {
    let document = DocumentId::new(document);
    let relay = LiveRelay::with_part_sizes(document.clone(), max_journal, snapshot_part, change_part);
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
fn the_relay_owns_the_next_version_per_document() {
    let (first, first_doc) = start("first");
    let (second, second_doc) = start("second");
    let ann = RemoteSession::connect(&first.url(), &token("ann", "first", Role::Edit, "s-ann"), first_doc.clone()).expect("ann connects");
    let (ann_session, _) = join(&ann, &first_doc, "ann", Join::New);
    let mut ann_replica = Replica::blank("ann", Role::Edit);
    write(&mut ann_replica, &ann, &first_doc, &ann_session, "ann", "A1", "1");
    write(&mut ann_replica, &ann, &first_doc, &ann_session, "ann", "B1", "2");
    assert_eq!(ann_replica.version(), 2, "the first document reaches two");

    // The second room counts from one: the sequence belongs to the document, not to the host.
    let eve = RemoteSession::connect(&second.url(), &token("eve", "second", Role::Edit, "s-eve"), second_doc.clone()).expect("eve connects");
    let (eve_session, _) = join(&eve, &second_doc, "eve", Join::New);
    let mut eve_replica = Replica::blank("eve", Role::Edit);
    write(&mut eve_replica, &eve, &second_doc, &eve_session, "eve", "A1", "9");
    assert_eq!(eve_replica.version(), 1, "the second document counts from one, not from the first's head");

    // A room is one document: a token minted for the first room cannot open the second.
    let foreign = token("ann", "first", Role::Edit, "s-ann");
    assert!(RemoteSession::connect(&second.url(), &foreign, second_doc).is_err(), "a token for another document is refused");
}

#[test]
fn a_lagging_writer_gaps_and_the_session_tail_closes_it() {
    let (server, document) = start("book");
    // Bob joins an empty room and never pumps, so his own replica stays at version 0.
    let bob = RemoteSession::connect(&server.url(), &token("bob", "book", Role::Edit, "s-bob"), document.clone()).expect("bob connects");
    let (bob_session, empty) = join(&bob, &document, "bob", Join::New);
    assert!(empty.is_empty(), "the room is fresh");
    let ann = RemoteSession::connect(&server.url(), &token("ann", "book", Role::Edit, "s-ann"), document.clone()).expect("ann connects");
    let (ann_session, _) = join(&ann, &document, "ann", Join::New);
    let mut ann_replica = Replica::blank("ann", Role::Edit);
    write(&mut ann_replica, &ann, &document, &ann_session, "ann", "A1", "1");
    write(&mut ann_replica, &ann, &document, &ann_session, "ann", "B1", "2");

    // Bob writes before replaying: the relay sequences his set at the next position, not the
    // local counter, so the submit reports a gap instead of inventing version 1.
    let mut bob_replica = Replica::blank("bob", Role::Edit);
    let at = CellRef::parse("C1").expect("a cell address");
    let gap = bob_replica
        .submit(&bob, &document, &bob_session, "bob", vec![Op::Cell { sheet: SheetKey(0), at, input: CellInput::Auto("=A1+B1".into()) }])
        .expect_err("the local replica is behind the relay");
    assert_eq!(gap, SubmitError::Gap { current: 0, got: 3 }, "the version is the relay's");

    // The relay already holds the accepted set: the admitted session replays it with the peers'.
    let tail = bob.subscribe(&document, &bob_session, Sequence(0)).expect("the admitted session replays");
    assert_eq!(tail.iter().map(|entry| entry.sequence.0).collect::<Vec<_>>(), vec![1, 2, 3]);
    let applied = bob_replica.apply_entries(&command_tail(&tail)).expect("the tail closes the gap");
    assert!(applied.iter().all(|step| !step.duplicate), "each set lands once");
    assert_eq!(bob_replica.version(), 3);
    assert_eq!(bob_replica.value(SheetKey(0), "C1"), Some(Value::Number(3.0)), "the accepted set kept bob's formula");

    // A replay on the same session is a duplicate and never moves the version.
    let replay = bob.subscribe(&document, &bob_session, Sequence(0)).expect("a replay is served");
    let duplicate = bob_replica.apply_entries(&command_tail(&replay)).expect("a replay is not a gap");
    assert!(duplicate.iter().all(|step| step.duplicate));
    assert_eq!(bob_replica.version(), 3);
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
fn the_relay_splits_a_snapshot_above_one_part_at_the_base_version() {
    let document = DocumentId::new("book");
    // A journal of one and a 16-byte part: after three writes the relay holds base 2 with the
    // snapshot spanning several parts, and the retained set 3 after it.
    let relay = LiveRelay::with_snapshot_part(document.clone(), 1, 16);
    let joined = Session::join(&relay, &document, &JoinRequest { display: "ann".into(), role: Role::Edit, resume: Join::New })
        .expect("the relay admits the session");
    let session = joined.session;
    let mut replica = Replica::blank("ann", Role::Edit);
    for (at, input) in [("A1", "1"), ("B1", "2"), ("C1", "3")] {
        let at = CellRef::parse(at).expect("a cell address");
        replica
            .submit(&relay, &document, &session, "ann", vec![Op::Cell { sheet: SheetKey(0), at, input: CellInput::Auto(input.into()) }])
            .expect("the relay sequences the set");
    }
    let (head, tail) = relay.subscribe(&document, &session, 0).expect("the session subscribes");
    assert_eq!(head, Sequence(3), "the subscription reports the head");

    let mut part_sequences = Vec::new();
    for entry in &tail {
        if let Body::Frame(frame) = &entry.body
            && frame.bytes().starts_with(b"GCSP")
        {
            part_sequences.push(entry.sequence);
            assert_eq!(&frame.bytes()[..4], b"GCSP", "every part carries the part magic");
            assert_eq!(u64::from_be_bytes(frame.bytes()[4..12].try_into().expect("a version")), 2, "parts carry the base version");
        }
    }
    assert!(part_sequences.len() >= 2, "the snapshot is split into parts");
    assert!(part_sequences.iter().all(|sequence| *sequence == Sequence(2)), "every part keeps the base sequence");
    assert_eq!(tail.last().map(|entry| entry.sequence), Some(Sequence(3)), "the retained set keeps its own version");
}

#[test]
fn a_room_above_one_frame_is_caught_up_at_a_lagging_client_without_loss() {
    let (server, document) = start_with_part("book", 1, 16);
    let ann = RemoteSession::connect(&server.url(), &token("ann", "book", Role::Edit, "s-ann"), document.clone()).expect("ann connects");
    let (ann_session, _) = join(&ann, &document, "ann", Join::New);
    let mut ann_replica = Replica::blank("ann", Role::Edit);
    write(&mut ann_replica, &ann, &document, &ann_session, "ann", "A1", "1");
    write(&mut ann_replica, &ann, &document, &ann_session, "ann", "B1", "2");
    write(&mut ann_replica, &ann, &document, &ann_session, "ann", "C1", "3");

    // Bob at 0 is below the compaction point: his join reply streams the snapshot as several
    // parts, which the client assembles into one snapshot before the retained set 3.
    let bob = RemoteSession::connect(&server.url(), &token("bob", "book", Role::Edit, "s-bob"), document.clone()).expect("bob connects");
    let (_bob_session, tail) = join(&bob, &document, "bob", Join::After(Sequence(0)));
    assert_eq!(tail.len(), 2, "one assembled snapshot and the retained set");
    assert!(matches!(tail[0].body, Body::Frame(_)), "the assembled snapshot leads the tail");
    let mut bob_replica = Replica::blank("bob", Role::Edit);
    bob_replica.apply_entries(&command_tail(&tail)).expect("the snapshot and the set apply");
    assert_eq!(bob_replica.version(), 3, "versions never move");
    assert_eq!(ann_replica.version(), 3, "the author's version is untouched");
    for (at, value) in [("A1", 1.0), ("B1", 2.0), ("C1", 3.0)] {
        assert_eq!(bob_replica.value(SheetKey(0), at), Some(Value::Number(value)), "{at} survived the split snapshot");
    }
}

#[test]
fn a_reconnect_after_compaction_reloads_the_split_snapshot() {
    let (server, document) = start_with_part("book", 1, 16);
    // Bob joins an empty room (ack 0), then the journal compacts past him.
    let bob = RemoteSession::connect(&server.url(), &token("bob", "book", Role::Edit, "s-bob"), document.clone()).expect("bob connects");
    let (bob_session, _) = join(&bob, &document, "bob", Join::New);
    let ann = RemoteSession::connect(&server.url(), &token("ann", "book", Role::Edit, "s-ann"), document.clone()).expect("ann connects");
    let (ann_session, _) = join(&ann, &document, "ann", Join::New);
    let mut ann_replica = Replica::blank("ann", Role::Edit);
    write(&mut ann_replica, &ann, &document, &ann_session, "ann", "A1", "1");
    write(&mut ann_replica, &ann, &document, &ann_session, "ann", "B1", "2");
    write(&mut ann_replica, &ann, &document, &ann_session, "ann", "C1", "3");

    // A resume from the acknowledged 0 is below the compaction point: the relay re-hands the
    // snapshot (in parts) and the retained tail, without moving any version.
    bob.reconnect().expect("the socket dials again");
    let (_, tail) = join(&bob, &document, "bob", Join::Session(bob_session.clone()));
    assert!(matches!(tail.first().map(|entry| &entry.body), Some(Body::Frame(_))), "the snapshot leads the resumed tail");
    let mut bob_replica = Replica::blank("bob", Role::Edit);
    bob_replica.apply_entries(&command_tail(&tail)).expect("the resumed snapshot and tail apply");
    assert_eq!(bob_replica.version(), 3);
    for (at, value) in [("A1", 1.0), ("B1", 2.0), ("C1", 3.0)] {
        assert_eq!(bob_replica.value(SheetKey(0), at), Some(Value::Number(value)), "{at} survived the reconnect");
    }

    // The resume acknowledged the tail; the next resume has nothing left.
    let (_, again) = join(&bob, &document, "bob", Join::Session(bob_session));
    assert!(again.is_empty(), "the second resume is empty");
}

#[test]
fn a_tail_subscription_catches_up_on_the_admitted_session() {
    let (server, document) = start("book");
    // Bob joins an empty room so his acknowledged version is 0; ann then writes set 1.
    let bob = RemoteSession::connect(&server.url(), &token("bob", "book", Role::Edit, "s-bob"), document.clone()).expect("bob connects");
    let (bob_session, _) = join(&bob, &document, "bob", Join::New);
    let ann = RemoteSession::connect(&server.url(), &token("ann", "book", Role::Edit, "s-ann"), document.clone()).expect("ann connects");
    let (ann_session, _) = join(&ann, &document, "ann", Join::New);
    let mut ann_replica = Replica::blank("ann", Role::Edit);
    write(&mut ann_replica, &ann, &document, &ann_session, "ann", "A1", "1");

    // The subscription serves the tail on bob's own session, with no join minted or dropped.
    let tail = bob.subscribe(&document, &bob_session, Sequence(0)).expect("the session subscribes");
    assert_eq!(tail.len(), 1, "one set, no snapshot");
    assert_eq!(tail[0].sequence, Sequence(1));
    let mut bob_replica = Replica::blank("bob", Role::Edit);
    bob_replica.apply_entries(&command_tail(&tail)).expect("the subscription tail applies");
    assert_eq!(bob_replica.version(), 1);
    assert_eq!(bob_replica.value(SheetKey(0), "A1"), Some(Value::Number(1.0)));

    // The subscription advanced the acknowledged version, so a resume of the same session is
    // empty: no second join was needed to learn where bob stood.
    let (_, resume) = join(&bob, &document, "bob", Join::Session(bob_session));
    assert!(resume.is_empty(), "the subscription moved the ack without a new join");

    // A subscription is bound to an admitted session: an unknown one is refused.
    let empty = bob.subscribe(&document, &craft_live::SessionId::new("no-such-session"), Sequence(1));
    assert!(empty.is_err(), "an unknown session cannot subscribe");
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

#[test]
fn an_invite_previews_without_consuming_and_redeems_once() {
    let document = DocumentId::new("book");
    let relay = LiveRelay::new(document.clone(), 100);
    let (invite, key) = relay.mint(&document, Access::Edit, None).expect("the relay mints an invite");
    assert_eq!(invite.document, document, "the invite names the room");
    assert_eq!(invite.access, Access::Edit);

    // A preview reads the link and never spends the key.
    let first = relay.arrive(&key).expect("the link previews");
    let second = relay.arrive(&key).expect("the link previews again");
    assert!(first.redeemable && second.redeemable, "previewing does not consume the key");
    assert_eq!(first.access, Access::Edit);

    // Exactly one redeemer gets the grant; a retry by the same redeemer replays it, a second
    // redeemer is refused.
    let OpenOutcome::Granted(grant) = relay.open(&key, "alice").expect("alice redeems once") else {
        panic!("the first redemption grants");
    };
    assert_eq!(grant.redeemer, "alice");
    assert_eq!(grant.invite, invite.id);
    assert!(!relay.arrive(&key).expect("the spent link still previews").redeemable, "a redeemed invite is not redeemable");
    assert_eq!(relay.open(&key, "bob"), Err(InviteError::AlreadyRedeemed));
    let OpenOutcome::Replayed(replay) = relay.open(&key, "alice").expect("alice retries after a lost response") else {
        panic!("a same-redeemer retry replays");
    };
    assert_eq!(replay, grant, "the retry returns the same grant, never a second one");
}

#[test]
fn revoking_a_key_does_not_end_an_issued_grant() {
    let document = DocumentId::new("book");
    let relay = LiveRelay::new(document.clone(), 100);

    // An unredeemed key dies with the invite.
    let (invite, key) = relay.mint(&document, Access::View, None).expect("mint");
    relay.revoke(&invite.id).expect("revoke");
    assert!(!relay.arrive(&key).expect("preview").redeemable, "a revoked invite is not redeemable");
    assert_eq!(relay.open(&key, "alice"), Err(InviteError::Revoked));

    // A redeemed key keeps its grant when the invite is revoked; ending the grant is its own call.
    let (invite, key) = relay.mint(&document, Access::Edit, None).expect("mint");
    let OpenOutcome::Granted(grant) = relay.open(&key, "alice").expect("redeem") else {
        panic!("the first redemption grants");
    };
    relay.revoke(&invite.id).expect("revoke the spent invite");
    let OpenOutcome::Replayed(replay) = relay.open(&key, "alice").expect("the grant survives the invite") else {
        panic!("a redeemed invite replays its grant");
    };
    assert_eq!(replay, grant);
    relay.revoke_grant(&grant.id).expect("revoke the grant");
    assert_eq!(relay.open(&key, "alice"), Err(InviteError::Revoked), "a revoked grant refuses a replay");
}

#[test]
fn an_expired_invite_refuses_redemption_but_still_previews() {
    let document = DocumentId::new("book");
    let relay = LiveRelay::new(document.clone(), 100);
    let (_, key) = relay.mint(&document, Access::Comment, Some(1_000)).expect("mint with expiry");
    relay.advance_ms(1_000);
    let preview = relay.arrive(&key).expect("the expired link previews the room");
    assert_eq!(preview.access, Access::Comment, "the link still names its access");
    assert!(!preview.redeemable, "an expired invite is not redeemable");
    assert_eq!(relay.open(&key, "alice"), Err(InviteError::Expired));
}

#[test]
fn unknown_keys_and_ids_are_refused() {
    let document = DocumentId::new("book");
    let relay = LiveRelay::new(document.clone(), 100);
    let key = InviteKey::new("no-such-key");
    assert_eq!(relay.arrive(&key), Err(InviteError::Unknown));
    assert_eq!(relay.open(&key, "alice"), Err(InviteError::Unknown));
    assert_eq!(relay.revoke(&InviteId::new("no-such-invite")), Err(InviteError::UnknownInviteOrGrant));
    assert_eq!(relay.revoke_grant(&GrantId::new("no-such-grant")), Err(InviteError::UnknownInviteOrGrant));
}

/// An editor mints an invite over the wire, a guest dials with the key alone (no cabinet
/// account), previews it without consuming, then redeems it exactly once.
#[test]
fn an_editor_mints_and_a_guest_redeems_once_over_the_transport() {
    let (server, document) = start("book");
    let ann = RemoteSession::connect(&server.url(), &token("ann", "book", Role::Edit, "s-ann"), document.clone()).expect("ann connects");
    let _ = join(&ann, &document, "ann", Join::New);
    let (invite, key) = Invites::mint(&ann, &document, Access::Edit, None).expect("the editor mints");
    assert_eq!(invite.document, document, "the invite names the room");
    assert_eq!(invite.access, Access::Edit);

    // The guest presents the key instead of a token. The preview never consumes it.
    let (guest, preview) = RemoteSession::connect_guest(&server.url(), key.as_str()).expect("the guest dials with the key");
    assert_eq!(preview.document, document);
    assert_eq!(preview.access, Access::Edit);
    assert!(preview.redeemable, "a fresh invite previews as redeemable");

    let OpenOutcome::Granted(grant) = Invites::open(&guest, &key, "alice").expect("alice redeems once") else {
        panic!("the first redemption grants");
    };
    assert_eq!(grant.redeemer, "alice");
    // A retry after a lost response is idempotent for the same redeemer; another redeemer loses.
    let OpenOutcome::Replayed(replay) = Invites::open(&guest, &key, "alice").expect("alice retries") else {
        panic!("a same-redeemer retry replays the grant");
    };
    assert_eq!(replay, grant, "the retry returns the same grant, never a second one");
    assert_eq!(Invites::open(&guest, &key, "bob"), Err(InviteError::AlreadyRedeemed));

    // A guest may join only after redeeming; the key's access is the role it joins with.
    let joined = Session::join(&guest, &document, &JoinRequest { display: "alice".into(), role: Role::Edit, resume: Join::New })
        .expect("the guest joins after redeeming");
    assert_eq!(joined.peer.role, Role::Edit, "the invite access becomes the role");
    assert_eq!(joined.peer.display, "alice");
}

/// A guest that only previews has not redeemed: a fresh join is refused until `open` records the
/// grant, so an unopened link cannot walk into the room.
#[test]
fn a_guest_must_open_the_invite_before_joining() {
    let (server, document) = start("book");
    let ann = RemoteSession::connect(&server.url(), &token("ann", "book", Role::Edit, "s-ann"), document.clone()).expect("ann connects");
    let _ = join(&ann, &document, "ann", Join::New);
    let (_, key) = Invites::mint(&ann, &document, Access::View, None).expect("mint");

    let (guest, _) = RemoteSession::connect_guest(&server.url(), key.as_str()).expect("the guest dials");
    let refused = Session::join(&guest, &document, &JoinRequest { display: "vic".into(), role: Role::View, resume: Join::New });
    assert!(refused.is_err(), "a previewed but unopened invite cannot join");

    Invites::open(&guest, &key, "vic").expect("the guest redeems");
    let joined = Session::join(&guest, &document, &JoinRequest { display: "vic".into(), role: Role::View, resume: Join::New })
        .expect("the guest joins after redeeming");
    assert_eq!(joined.peer.role, Role::View);
}

/// The invite contract carries no session, so the relay cannot check a role itself: the transport
/// refuses a mint from a viewer.
#[test]
fn only_an_editor_mints_over_the_transport() {
    let (server, document) = start("book");
    let viewer = RemoteSession::connect(&server.url(), &token("vic", "book", Role::View, "s-vic"), document.clone()).expect("vic connects");
    let _ = join(&viewer, &document, "vic", Join::New);
    assert!(Invites::mint(&viewer, &document, Access::View, None).is_err(), "a viewer cannot mint");
}

/// Revoking an unredeemed key kills it over the wire while the link still previews the room.
#[test]
fn a_revoked_invite_still_previews_but_refuses_redemption() {
    let (server, document) = start("book");
    let ann = RemoteSession::connect(&server.url(), &token("ann", "book", Role::Edit, "s-ann"), document.clone()).expect("ann connects");
    let _ = join(&ann, &document, "ann", Join::New);
    let (invite, key) = Invites::mint(&ann, &document, Access::Comment, None).expect("mint");
    Invites::revoke(&ann, &invite.id).expect("the editor revokes the key");

    let (guest, preview) = RemoteSession::connect_guest(&server.url(), key.as_str()).expect("the revoked link still dials");
    assert_eq!(preview.access, Access::Comment, "the link still names its access");
    assert!(!preview.redeemable, "a revoked invite is not redeemable");
    assert_eq!(Invites::open(&guest, &key, "alice"), Err(InviteError::Revoked));
}

/// Revoking an invite leaves a grant it already issued; the grant's own revocation ends the
/// admission: the session a guest holds is refused, a reconnect under the same key cannot resume,
/// and the link still previews its room.
#[test]
fn revoking_the_grant_ends_the_guest_admission_but_revoking_the_invite_does_not() {
    let (server, document) = start("book");
    let ann = RemoteSession::connect(&server.url(), &token("ann", "book", Role::Edit, "s-ann"), document.clone()).expect("ann connects");
    let _ = join(&ann, &document, "ann", Join::New);
    let (invite, key) = Invites::mint(&ann, &document, Access::Edit, None).expect("the editor mints");

    let (guest, _) = RemoteSession::connect_guest(&server.url(), key.as_str()).expect("the guest dials with the key");
    let OpenOutcome::Granted(grant) = Invites::open(&guest, &key, "alice").expect("alice redeems") else {
        panic!("the first redemption grants");
    };
    let (session, _) = join(&guest, &document, "alice", Join::New);

    // The spent invite dies; the grant lives, so the guest keeps writing and its reconnect resumes
    // the same session.
    Invites::revoke(&ann, &invite.id).expect("the editor revokes the spent invite");
    let mut replica = Replica::blank("alice", Role::Edit);
    write(&mut replica, &guest, &document, &session, "alice", "A1", "7");
    guest.reconnect().expect("the guest reconnects");
    let request = JoinRequest { display: "alice".into(), role: Role::Edit, resume: Join::Session(session.clone()) };
    let _ = Session::join(&guest, &document, &request).expect("the grant survives the invite");

    // The grant is the separate call: it ends the admission, so the held connection is refused and
    // a reconnect cannot resume. The refusal names the grant, not an unknown session, so a guest
    // whose socket is still open learns why the room went away on its next poll.
    Invites::revoke_grant(&ann, &grant.id).expect("the editor ends the grant");
    let held = guest.subscribe(&document, &session, Sequence(0)).expect_err("the held session is refused at once");
    assert!(held.to_string().contains("revoked"), "the refusal names the grant, not an unknown session: {held}");
    guest.reconnect().expect("the key still opens a socket");
    let refused = Session::join(&guest, &document, &request).expect_err("a revoked grant admits no session");
    assert!(refused.to_string().contains("revoked"), "{refused}");

    // A fresh guest under the same key previews the room, cannot open it again, and cannot join.
    let (late, preview) = RemoteSession::connect_guest(&server.url(), key.as_str()).expect("the revoked link still dials");
    assert!(!preview.redeemable, "a revoked grant makes the invite unredeemable");
    assert_eq!(Invites::open(&late, &key, "alice"), Err(InviteError::Revoked), "the grant is gone, not replayed");
    let fresh = JoinRequest { display: "alice".into(), role: Role::Edit, resume: Join::New };
    assert!(Session::join(&late, &document, &fresh).is_err(), "a fresh join is refused after the grant is revoked");
}

/// An invite minted with an expiry already past previews the room and refuses redemption.
#[test]
fn an_expired_invite_still_previews_but_refuses_redemption() {
    let (server, document) = start("book");
    let ann = RemoteSession::connect(&server.url(), &token("ann", "book", Role::Edit, "s-ann"), document.clone()).expect("ann connects");
    let _ = join(&ann, &document, "ann", Join::New);
    let (_, key) = Invites::mint(&ann, &document, Access::Edit, Some(0)).expect("mint with an expiry already past");

    let (guest, preview) = RemoteSession::connect_guest(&server.url(), key.as_str()).expect("the expired link still dials");
    assert!(!preview.redeemable, "an expired invite is not redeemable");
    assert_eq!(Invites::open(&guest, &key, "alice"), Err(InviteError::Expired));
}

/// A token that is neither a cabinet JWT nor a known invite key is refused at the handshake.
#[test]
fn an_unknown_invite_key_is_refused_at_the_handshake() {
    let (server, _document) = start("book");
    assert!(RemoteSession::connect_guest(&server.url(), "no-such-key").is_err(), "the handshake refuses an unknown key");
}

/// A document maps to one conversation: an editor posts, the author is the session display (not
/// the wire), and a reader's cursor replays exactly the messages it has not seen.
#[test]
fn a_conversation_posts_reads_and_replays_over_the_transport() {
    let (server, document) = start("book");
    let ann = RemoteSession::connect(&server.url(), &token("ann", "book", Role::Edit, "s-ann"), document.clone()).expect("ann connects");
    let _ = join(&ann, &document, "ann", Join::New);

    let conversation = Conversations::conversation_for(&ann, &document).expect("the document maps").expect("the relay has a conversation");
    assert_eq!(Conversations::conversation_for(&ann, &document).expect("the mapping is stable"), Some(conversation.clone()));
    assert!(Conversations::read(&ann, &conversation, None).expect("a fresh conversation is empty").is_empty());

    let first = Conversations::post(&ann, &conversation, "ann", "hello").expect("the editor posts");
    assert_eq!(first.author, "ann");
    assert_eq!(first.body, "hello");
    assert_eq!(first.id, 1, "the first message id is 1, so a `since` cursor reads it");
    // The wire's author argument is not trusted: the admitted session's display names the post.
    let second = Conversations::post(&ann, &conversation, "mallory", "again").expect("the editor posts again");
    assert_eq!(second.author, "ann", "a client cannot post as somebody else");
    assert!(second.id > first.id);

    // A reader with a view role lists the record and replays only what follows its cursor.
    let bob = RemoteSession::connect(&server.url(), &token("bob", "book", Role::View, "s-bob"), document.clone()).expect("bob connects");
    let _ = join(&bob, &document, "bob", Join::New);
    let listed = Conversations::read(&bob, &conversation, None).expect("a viewer may read");
    assert_eq!(listed, vec![first.clone(), second.clone()], "the whole record is in order");
    assert_eq!(Conversations::read(&bob, &conversation, Some(first.id)).expect("the cursor replays the tail"), vec![second.clone()]);
    assert!(Conversations::read(&bob, &conversation, Some(second.id)).expect("nothing after the head").is_empty());

    // A viewer may read but not post; the transport refuses before the relay sees the call.
    assert_eq!(Conversations::post(&bob, &conversation, "bob", "nope"), Err(ConversationError::Refused), "a viewer cannot post");
}

/// A commenter is not an editor either: it reads the conversation and is refused a post.
#[test]
fn a_commenter_reads_but_does_not_post() {
    let (server, document) = start("book");
    let ann = RemoteSession::connect(&server.url(), &token("ann", "book", Role::Edit, "s-ann"), document.clone()).expect("ann connects");
    let _ = join(&ann, &document, "ann", Join::New);
    let conversation = Conversations::conversation_for(&ann, &document).expect("maps").expect("a conversation");
    Conversations::post(&ann, &conversation, "ann", "hello").expect("the editor posts");

    let commenter = RemoteSession::connect(&server.url(), &token("cal", "book", Role::Comment, "s-cal"), document.clone()).expect("cal connects");
    let _ = join(&commenter, &document, "cal", Join::New);
    assert_eq!(Conversations::read(&commenter, &conversation, None).expect("a commenter reads").len(), 1);
    assert_eq!(Conversations::post(&commenter, &conversation, "cal", "nope"), Err(ConversationError::Refused), "a commenter cannot post");
}

/// A guest that redeemed an edit invite posts as its joining display, so the guest path needs no
/// cabinet account and still cannot spoof an author.
#[test]
fn a_guest_with_edit_access_posts_under_its_display() {
    let (server, document) = start("book");
    let ann = RemoteSession::connect(&server.url(), &token("ann", "book", Role::Edit, "s-ann"), document.clone()).expect("ann connects");
    let _ = join(&ann, &document, "ann", Join::New);
    let (_, key) = Invites::mint(&ann, &document, Access::Edit, None).expect("the editor mints");

    let (guest, _) = RemoteSession::connect_guest(&server.url(), key.as_str()).expect("the guest dials with the key");
    Invites::open(&guest, &key, "alice").expect("the guest redeems");
    Session::join(&guest, &document, &JoinRequest { display: "alice".into(), role: Role::Edit, resume: Join::New })
        .expect("the guest joins after redeeming");

    let conversation = Conversations::conversation_for(&guest, &document).expect("maps").expect("a conversation");
    let message = Conversations::post(&guest, &conversation, "alice", "hi from a guest").expect("an edit guest posts");
    assert_eq!(message.author, "alice");
    assert_eq!(message.body, "hi from a guest");
}

/// The `Texts` surface over the transport: character operations merge without moving a version,
/// a repeat does not duplicate, and a viewer may read but not write.
#[test]
fn a_cell_text_converges_over_the_transport_and_a_viewer_cannot_write_it() {
    let (server, document) = start("book");
    let ann = RemoteSession::connect(&server.url(), &token("ann", "book", Role::Edit, "s-ann"), document.clone()).expect("ann connects");
    let _ = join(&ann, &document, "ann", Join::New);
    let text = cell_text_id(SheetKey(0), CellRef::parse("A1").expect("a cell address"));
    Texts::create(&ann, &document, &text).expect("ann creates the text");

    let mut draft = TextDraft::new(text.clone(), ReplicaId(1));
    let ops = draft.append("hello");
    for op in &ops {
        Texts::apply(&ann, &document, &text, op).expect("ann merges the op");
    }
    assert_eq!(Texts::text(&ann, &document, &text).expect("the text reads"), "hello");

    // A second editor applies the same operations again; the engine de-duplicates by element id.
    let bob = RemoteSession::connect(&server.url(), &token("bob", "book", Role::Edit, "s-bob"), document.clone()).expect("bob connects");
    let _ = join(&bob, &document, "bob", Join::New);
    for op in &ops {
        Texts::apply(&bob, &document, &text, op).expect("a repeat is accepted");
    }
    assert_eq!(Texts::text(&bob, &document, &text).expect("the text reads"), "hello", "a repeat does not duplicate");

    // A viewer reads the merged text and is refused a write by the transport.
    let vic = RemoteSession::connect(&server.url(), &token("vic", "book", Role::View, "s-vic"), document.clone()).expect("vic connects");
    let _ = join(&vic, &document, "vic", Join::New);
    assert_eq!(Texts::text(&vic, &document, &text).expect("a viewer reads"), "hello");
    assert_eq!(Texts::apply(&vic, &document, &text, &ops[0]), Err(TextError::Invalid), "a viewer cannot write a text");
}

/// A text is created before it is used, is bound to its document, and an operation against a
/// missing text is refused without inventing one.
#[test]
fn a_text_must_be_created_and_is_scoped_to_its_document() {
    let (server, document) = start("book");
    let ann = RemoteSession::connect(&server.url(), &token("ann", "book", Role::Edit, "s-ann"), document.clone()).expect("ann connects");
    let _ = join(&ann, &document, "ann", Join::New);
    let text = cell_text_id(SheetKey(0), CellRef::parse("A1").expect("a cell address"));

    assert_eq!(Texts::text(&ann, &document, &text), Err(TextError::Unknown), "a text is created before it is read");
    let op = TextDraft::new(text.clone(), ReplicaId(1)).append("x").remove(0);
    assert_eq!(Texts::apply(&ann, &document, &text, &op), Err(TextError::Unknown), "an apply needs a created text");
    Texts::create(&ann, &document, &text).expect("the text is created");

    // The connection is bound to its document; another id is refused before the wire.
    let other = DocumentId::new("other");
    assert!(Texts::create(&ann, &other, &text).is_err(), "a text cannot be created under a foreign document");
}

#[test]
fn a_per_user_undo_after_a_chunked_snapshot_lands_on_the_next_version() {
    let (server, document) = start_with_part("book", 1, 16);
    let ann = RemoteSession::connect(&server.url(), &token("ann", "book", Role::Edit, "s-ann"), document.clone()).expect("ann connects");
    let (ann_session, _) = join(&ann, &document, "ann", Join::New);
    let mut ann_replica = Replica::blank("ann", Role::Edit);
    write(&mut ann_replica, &ann, &document, &ann_session, "ann", "A1", "1");
    write(&mut ann_replica, &ann, &document, &ann_session, "ann", "B1", "2");
    write(&mut ann_replica, &ann, &document, &ann_session, "ann", "C1", "3");

    // Bob joins at 0, below the compaction point: the reply is a snapshot split into parts and
    // the retained set, which the client assembles before the tail applies.
    let bob = RemoteSession::connect(&server.url(), &token("bob", "book", Role::Edit, "s-bob"), document.clone()).expect("bob connects");
    let (bob_session, tail) = join(&bob, &document, "bob", Join::After(Sequence(0)));
    assert!(tail.len() >= 2, "a part-carrying snapshot and the retained set");
    let mut bob_replica = Replica::blank("bob", Role::Edit);
    bob_replica.apply_entries(&command_tail(&tail)).expect("the split snapshot and the set apply");
    assert_eq!(bob_replica.version(), 3, "the chunked catch-up keeps the relay's version");

    // Bob's own ordered step after the chunk boundary, and a lock-free text entry beside it.
    write(&mut bob_replica, &bob, &document, &bob_session, "bob", "D1", "4");
    assert_eq!(bob_replica.version(), 4);
    let text = cell_text_id(SheetKey(0), CellRef::parse("A1").expect("a cell address"));
    Texts::create(&bob, &document, &text).expect("bob creates the text in the room");
    let mut draft = TextDraft::new(text.clone(), ReplicaId(1));
    for op in draft.append("note") {
        bob.apply(&document, &text, &op).expect("the text merges over the transport");
    }
    assert_eq!(bob_replica.version(), 4, "a text entry moves no version");

    // The undo is bob's own step only and lands on the next ordered position after the chunked
    // catch-up; the lock-free text is not in the history, so it stays.
    let undo = bob_replica.undo_as("bob").expect("bob undoes his own step");
    assert_eq!(undo.actor, "bob");
    assert_eq!(undo.version, 5, "the undo follows the step across the chunk boundary");
    assert_eq!(bob_replica.value(SheetKey(0), "D1"), Some(Value::Empty), "bob's write is gone");
    assert_eq!(bob_replica.version(), 5);
    assert_eq!(Texts::text(&bob, &document, &text), Ok("note".to_owned()), "the per-user history never names the lock-free text");
    for (at, value) in [("A1", 1.0), ("B1", 2.0), ("C1", 3.0)] {
        assert_eq!(bob_replica.value(SheetKey(0), at), Some(Value::Number(value)), "ann's {at} survived bob's undo");
    }
}

#[test]
fn a_change_set_above_one_part_is_split_at_its_own_version() {
    let document = DocumentId::new("book");
    // A 24-byte part and a set of about two hundred bytes: several parts, one version.
    let relay = LiveRelay::with_part_sizes(document.clone(), 100, 4 * 1024 * 1024, 24);
    let joined = Session::join(&relay, &document, &JoinRequest { display: "ann".into(), role: Role::Edit, resume: Join::New })
        .expect("the relay admits the session");
    let mut replica = Replica::blank("ann", Role::Edit);
    let at = CellRef::parse("A1").expect("a cell address");
    let change = replica
        .submit(&relay, &document, &joined.session, "ann", vec![Op::Cell { sheet: SheetKey(0), at, input: CellInput::Auto("x".repeat(80)) }])
        .expect("the relay sequences the set");
    let encoded = serde_json::to_vec(&change).expect("the set encodes");
    assert!(encoded.len() > 24, "the set is above one part");

    let (head, tail) = relay.subscribe(&document, &joined.session, 0).expect("the session subscribes");
    assert_eq!(head, Sequence(1));
    let mut slices = Vec::new();
    let mut total = 0u32;
    for entry in &tail {
        let Body::Frame(frame) = &entry.body else { continue };
        let bytes = frame.bytes();
        if !bytes.starts_with(b"GCCS") {
            continue;
        }
        assert!(bytes.len() <= 24 + 20, "a part stays within its payload plus the header");
        assert_eq!(entry.sequence, Sequence(1), "every part keeps the set's own version");
        let version = u64::from_be_bytes(bytes[4..12].try_into().expect("a version"));
        let index = u32::from_be_bytes(bytes[12..16].try_into().expect("an index"));
        total = u32::from_be_bytes(bytes[16..20].try_into().expect("a total"));
        assert_eq!(version, 1, "the header names the set");
        assert_eq!(index as usize, slices.len(), "the parts arrive in order");
        slices.push(bytes[20..].to_vec());
    }
    assert!(total >= 2, "the set does not fit one part");
    assert_eq!(slices.len(), total as usize, "every part arrived once");
    // The relay authors the set, so its actor is the session, not the local argument; the ops
    // and the version are what the parts must reproduce.
    let assembled: ChangeSet = serde_json::from_slice(&slices.concat()).expect("the assembled parts are the set");
    assert_eq!(assembled.version, 1, "the assembled set keeps its version");
    assert_eq!(assembled.ops, change.ops, "the assembled parts are the set's operations");
    assert_eq!(tail.len(), total as usize, "the set is split whole: the tail is the part run and nothing else");
}

#[test]
fn a_change_set_submitted_in_parts_takes_one_version_and_a_lost_part_holds_it_back() {
    let (server, document) = start_with_sizes("book", 100, 4 * 1024 * 1024, 12);
    let ann = RemoteSession::connect(&server.url(), &token("ann", "book", Role::Edit, "s-ann"), document.clone()).expect("ann connects");
    let (ann_session, _) = join(&ann, &document, "ann", Join::New);
    let bob = RemoteSession::connect(&server.url(), &token("bob", "book", Role::Edit, "s-bob"), document.clone()).expect("bob connects");
    let (bob_session, _) = join(&bob, &document, "bob", Join::New);
    let at = CellRef::parse("A1").expect("a cell address");
    let ops = vec![Op::Cell { sheet: SheetKey(0), at, input: CellInput::Auto("hello chunk".into()) }];
    let proposal = Proposal { actor: "ann".into(), origin: Origin::Edit, ops, recalc: None };
    let body = proposal.to_body().expect("the proposal encodes");
    Session::acquire(&ann, &document, &ann_session, &Scope::new(CHANGE_SCOPE), 5_000).expect("the change scope is locked");
    let payload = match &body {
        Body::Command { payload, .. } => payload.len(),
        _ => 0,
    };
    assert!(payload > 12, "the set needs more than one part");

    // Only the first slice reaches the relay: the set stays incomplete, so no version moves and
    // the peer is handed nothing.
    let stopped = ann.submit_in_parts(&document, &ann_session, body.clone(), 12, Some(0)).expect("the first part is taken");
    assert_eq!(stopped, None, "an unfinished set answers no version");
    let tail = bob.subscribe(&document, &bob_session, Sequence(0)).expect("bob subscribes");
    assert!(tail.is_empty(), "a lost part moves no version and hands nothing out");

    // The whole set: part 0 is sent again, so a repeated slice is ignored, and part 1 refuses a
    // second set of bytes under the same name instead of applying it twice.
    let sequence = ann.submit_in_parts(&document, &ann_session, body.clone(), 12, None).expect("the set completes");
    assert_eq!(sequence, Some(Sequence(1)), "one set, one version");
    let tail = bob.subscribe(&document, &bob_session, Sequence(0)).expect("bob reads the tail");
    assert_eq!(tail.len(), 1, "the parts assemble into one entry, not a part run");
    assert_eq!(tail[0].sequence, Sequence(1));
    assert!(matches!(tail[0].body, Body::Frame(_)), "the assembled entry is a change-set frame");
    if let Body::Frame(frame) = &tail[0].body {
        assert_ne!(&frame.bytes()[..4], b"GCCS", "the peer sees the set, not its frames");
        let assembled: ChangeSet = serde_json::from_slice(frame.bytes()).expect("the assembled frame is the set");
        assert_eq!(assembled.version, 1, "the assembled bytes are the set the relay applied");
        assert_eq!(assembled.ops.len(), 1, "the set's one operation survived the parts");
    }
    let mut bob_replica = Replica::blank("bob", Role::Edit);
    bob_replica.apply_entries(&command_tail(&tail)).expect("the assembled set applies");
    assert_eq!(bob_replica.version(), 1, "the peer lands on the relay's version");
    assert_eq!(bob_replica.value(SheetKey(0), "A1"), Some(Value::text("hello chunk")));

    // A set above the part budget is refused by name and leaves the connection and the journal
    // alone: the caller reads why instead of losing the socket.
    let refused = ann.submit_in_parts(&document, &ann_session, body, 1, None);
    assert!(refused.is_err(), "a set above the part budget is refused");
    if let Err(SessionError::Invalid(message)) = refused {
        assert!(message.contains("part budget"), "the refusal names the budget: {message}");
    }
    let tail = bob.subscribe(&document, &bob_session, Sequence(1)).expect("bob subscribes");
    assert!(tail.is_empty(), "the refusal moved no version");
}

/// A workbook big enough that its snapshot does not fit one transport frame: the relay's own
/// split and the assembler's inverse, measured instead of the 16-byte parts the other cases use.
///
/// Env-gated like the adapter's big-workbook case: without `CRAFT_BIG_WORKBOOK=1` it returns at
/// once and says it skipped.
#[test]
#[allow(clippy::disallowed_methods)] // a native-only measurement: the clock is read off wasm
fn the_relay_splits_a_real_oversized_workbook_snapshot_into_frames() {
    if std::env::var("CRAFT_BIG_WORKBOOK").as_deref() != Ok("1") {
        eprintln!("skipped the oversized workbook snapshot; set CRAFT_BIG_WORKBOOK=1 to measure it");
        return;
    }
    const ROWS: u32 = 10_000;
    const COLS: u32 = 3;
    const PAD: usize = 600;
    const PART: usize = 4 * 1024 * 1024;

    let document = DocumentId::new("bigbook");
    let relay = LiveRelay::with_snapshot_part(document.clone(), 1, PART);
    let joined = Session::join(&relay, &document, &JoinRequest { display: "seed".into(), role: Role::Edit, resume: Join::New })
        .expect("the relay admits the seed");
    let session = joined.session;
    let mut seed = Replica::blank("seed", Role::Edit);
    // One set fills the sheet with 30 000 text cells of about 600 bytes: enough volume for the
    // snapshot, not a formula workload. The set stays one order of magnitude below the capture's
    // quadratic de-duplication so the seeding time measures the transport, not the test.
    let text = |row: u32, col: u32| format!("r{row}c{col}-{}", "x".repeat(PAD));
    let ops: Vec<Op> = (0..ROWS)
        .flat_map(|row| (0..COLS).map(move |col| Op::Cell { sheet: SheetKey(0), at: CellRef::new(row, col), input: CellInput::Auto(text(row, col)) }))
        .collect();
    let started = std::time::Instant::now();
    seed.submit(&relay, &document, &session, "seed", ops).expect("the seed set is sequenced");
    // A second set moves the compaction point above the big one, so the big document is the
    // snapshot a joiner below the base receives.
    let small = vec![Op::Cell { sheet: SheetKey(0), at: CellRef::new(ROWS + 4, 0), input: CellInput::Auto("after".into()) }];
    seed.submit(&relay, &document, &session, "seed", small).expect("the room moves past the big set");
    let seed = started.elapsed();

    let late = Session::join(&relay, &document, &JoinRequest { display: "late".into(), role: Role::Edit, resume: Join::After(Sequence(0)) })
        .expect("the relay admits the late peer");
    let tail = late.tail;
    let mut slices = Vec::new();
    let (mut version, mut total) = (None, None);
    for entry in &tail {
        let Body::Frame(frame) = &entry.body else { continue };
        let bytes = frame.bytes();
        if !bytes.starts_with(b"GCSP") {
            continue;
        }
        assert!(bytes.len() <= PART + 20, "a part stays within its payload plus the 20-byte header");
        assert!(bytes.len().div_ceil(3) * 4 < 16 * 1024 * 1024, "a part stays under the 16 MiB frame limit on the wire");
        let at = u64::from_be_bytes(bytes[4..12].try_into().expect("a version"));
        let index = u32::from_be_bytes(bytes[12..16].try_into().expect("an index"));
        let count = u32::from_be_bytes(bytes[16..20].try_into().expect("a total"));
        match version {
            None => version = Some(at),
            Some(seen) => assert_eq!(seen, at, "every part carries the base version"),
        }
        match total {
            None => total = Some(count),
            Some(seen) => assert_eq!(seen, count, "every part carries the same total"),
        }
        assert_eq!(index as usize, slices.len(), "the parts arrive in order");
        slices.push(bytes[20..].to_vec());
    }
    let count = total.expect("the join carries a split snapshot");
    assert!(count >= 2, "the snapshot does not fit one part");
    assert_eq!(tail.len(), count as usize + 1, "the split snapshot and the retained set");

    let assembled: Vec<u8> = slices.concat();
    let snapshot = Snapshot::decode(&assembled).expect("the assembled bytes are a snapshot");
    assert_eq!(snapshot.image.version, 1, "the snapshot installs the base version");
    assert_eq!(snapshot.image.workbook.sheets.len(), 1);
    assert_eq!(snapshot.image.workbook.sheets[0].cells.iter().count(), (ROWS * COLS) as usize);
    let mut replica = Replica::blank("late", Role::Edit);
    replica.apply_snapshot(snapshot).expect("the assembled snapshot installs");
    assert_eq!(replica.version(), 1);
    assert_eq!(replica.value(SheetKey(0), "C10000"), Some(Value::text(text(ROWS - 1, COLS - 1))), "the last seeded cell arrived");
    let retained = command_tail(&tail[count as usize..]);
    replica.apply_entries(&retained).expect("the retained set applies after the parts");
    assert_eq!(replica.version(), 2);
    assert_eq!(replica.value(SheetKey(0), "A10005"), Some(Value::text("after")));

    eprintln!(
        "BIG_WORKBOOK_SPLIT cells={} parts={count} payload_max={PART} assembled_bytes={} seed_ms={:.1}",
        ROWS * COLS,
        assembled.len(),
        seed.as_secs_f64() * 1000.0,
    );
}

/// A structural undo carries the whole document image, and the contract keeps that operation
/// local: only the replica authors it, so a caller's set is refused by name. The refusal must come
/// back as an error on a live link — after the set has crossed in parts — not as a dropped socket.
#[test]
fn an_image_set_the_contract_keeps_local_is_refused_in_parts_not_by_dropping_the_link() {
    let (server, document) = start_with_sizes("book", 100, 4 * 1024 * 1024, 128);
    let ann = RemoteSession::connect(&server.url(), &token("ann", "book", Role::Edit, "s-ann"), document.clone()).expect("ann connects");
    let (ann_session, _) = join(&ann, &document, "ann", Join::New);
    let bob = RemoteSession::connect(&server.url(), &token("bob", "book", Role::Edit, "s-bob"), document.clone()).expect("bob connects");
    let (bob_session, _) = join(&bob, &document, "bob", Join::New);
    let mut ann_replica = Replica::blank("ann", Role::Edit);
    write(&mut ann_replica, &ann, &document, &ann_session, "ann", "A1", "1");
    ann_replica
        .author(vec![Op::Cell { sheet: SheetKey(0), at: CellRef::new(0, 1), input: CellInput::Auto("2".into()) }])
        .expect("the local set authors");
    ann_replica.author(vec![Op::InsertLines { sheet: SheetKey(0), axis: Axis::Rows, at: 1, count: 1 }]).expect("the structural step authors");
    let undo = ann_replica.undo().expect("the structural step reverts");
    let body = undo.to_body().expect("the image set encodes");
    let payload = serde_json::to_vec(&undo).expect("the image set encodes");
    assert!(payload.len() > 128, "the image set needs more than one part");

    Session::acquire(&ann, &document, &ann_session, &Scope::new(CHANGE_SCOPE), 60_000).expect("the change scope is locked");
    let refused = ann.submit_in_parts(&document, &ann_session, body, 128, None);
    assert!(refused.is_err(), "a caller's image set is refused");
    if let Err(SessionError::Invalid(message)) = &refused {
        assert!(message.contains("undo and redo operations are built by the replica"), "the refusal names the rule: {message}");
    }

    // Nothing moved and the link is alive: the next ordered set lands exactly where the journal
    // stood, and the peer reads the first set and that one, with no image between them.
    let at = CellRef::parse("C1").expect("a cell address");
    let next = Proposal {
        actor: "ann".into(),
        origin: Origin::Edit,
        ops: vec![Op::Cell { sheet: SheetKey(0), at, input: CellInput::Auto("3".into()) }],
        recalc: None,
    };
    let sequenced = Session::submit(&ann, &document, &ann_session, next.to_body().expect("the next set encodes")).expect("the next set is sequenced");
    assert_eq!(sequenced, Sequence(2), "the refusal took no version");
    let tail = bob.subscribe(&document, &bob_session, Sequence(0)).expect("bob subscribes");
    assert_eq!(tail.len(), 2, "the first set and the one after the refusal, no image");
    assert_eq!(tail.last().map(|entry| entry.sequence), Some(Sequence(2)), "the journal keeps its order");
}

/// A bulk paste is the real set that reaches twenty megabytes: thirty-three thousand padded cells
/// are about the same bytes as the structural image, and a client submits them and a peer
/// assembles them in both directions. The structural image itself is submitted in parts and
/// refused by the contract, as the case above proves; here the same volume travels and applies.
///
/// Env-gated like the adapter's big-workbook case: without `CRAFT_BIG_WORKBOOK=1` it returns at
/// once and says it skipped.
#[test]
#[allow(clippy::disallowed_methods)] // a native-only measurement: the clock is read off wasm
fn a_real_oversized_change_set_travels_both_ways_in_parts() {
    if std::env::var("CRAFT_BIG_WORKBOOK").as_deref() != Ok("1") {
        eprintln!("skipped the oversized change set; set CRAFT_BIG_WORKBOOK=1 to measure it");
        return;
    }
    const ROWS: u32 = 11_000;
    const COLS: u32 = 3;
    const PAD: usize = 600;
    const PART: usize = 4 * 1024 * 1024;
    const FRAME_LIMIT: usize = 16 * 1024 * 1024;

    let (server, document) = start_with_journal("bigimage", 100);
    let ann = RemoteSession::connect(&server.url(), &token("ann", "bigimage", Role::Edit, "s-ann"), document.clone()).expect("ann connects");
    let (ann_session, _) = join(&ann, &document, "ann", Join::New);
    let mut ann_replica = Replica::blank("ann", Role::Edit);
    let text = |row: u32, col: u32| format!("r{row}c{col}-{}", "x".repeat(PAD));
    let seed: Vec<Op> = (0..ROWS)
        .flat_map(|row| (0..COLS).map(move |col| Op::Cell { sheet: SheetKey(0), at: CellRef::new(row, col), input: CellInput::Auto(text(row, col)) }))
        .collect();
    let started = std::time::Instant::now();
    let set = ann_replica.author(seed).expect("the seed set authors locally");
    let set_bytes = serde_json::to_vec(&set).expect("the set encodes").len();
    assert!(set_bytes > FRAME_LIMIT, "the set is above one frame: {set_bytes}");
    Session::acquire(&ann, &document, &ann_session, &Scope::new(CHANGE_SCOPE), 60_000).expect("the change scope is locked");
    let sequenced =
        Session::submit(&ann, &document, &ann_session, set.to_body().expect("the set encodes")).expect("the oversized set travels in parts");
    assert_eq!(sequenced, Sequence(1), "one set, one version");
    let authored = started.elapsed();

    // A peer below the set receives it in parts that keep version 1 and assembles the same bytes
    // before the adapter sees one entry.
    let bob = RemoteSession::connect(&server.url(), &token("bob", "bigimage", Role::Edit, "s-bob"), document.clone()).expect("bob connects");
    let (_bob_session, tail) = join(&bob, &document, "bob", Join::After(Sequence(0)));
    assert_eq!(tail.len(), 1, "one assembled set, not a part run");
    assert_eq!(tail[0].sequence, Sequence(1), "the set keeps its version");
    assert!(matches!(tail[0].body, Body::Frame(_)), "the assembled set is one frame");
    if let Body::Frame(frame) = &tail[0].body {
        // The relay authors the set, so its actor is the session and its bytes differ from the
        // proposer's by that name; the version and every operation must come back whole.
        let assembled: ChangeSet = serde_json::from_slice(frame.bytes()).expect("the assembled frame is the set");
        assert_eq!(assembled.version, 1, "the assembled set keeps its version");
        assert_eq!(assembled.ops.len(), (ROWS * COLS) as usize, "every operation survived the parts");
    }
    let mut bob_replica = Replica::blank("bob", Role::Edit);
    bob_replica.apply_entries(&command_tail(&tail)).expect("the assembled set applies");
    assert_eq!(bob_replica.version(), 1, "versions never moved");
    assert_eq!(bob_replica.value(SheetKey(0), "C11000"), Some(Value::text(text(ROWS - 1, COLS - 1))), "the last seeded cell arrived");

    // The structural image is the same volume, submitted in parts and refused by the contract on
    // the live link; a small set after it lands on version 2, so the refusal moved nothing.
    ann_replica.author(vec![Op::InsertLines { sheet: SheetKey(0), axis: Axis::Rows, at: 5, count: 2 }]).expect("the structural step authors");
    let undo = ann_replica.undo().expect("the structural step reverts");
    let undo_bytes = serde_json::to_vec(&undo).expect("the undo encodes").len();
    assert!(undo_bytes > FRAME_LIMIT, "the image is above one frame: {undo_bytes}");
    let refused = ann.submit_in_parts(&document, &ann_session, undo.to_body().expect("the undo encodes"), PART, None);
    assert!(refused.is_err(), "a caller's image set is refused after crossing the link in parts");
    let at = CellRef::parse("A11001").expect("a cell address");
    let next = Proposal {
        actor: "ann".into(),
        origin: Origin::Edit,
        ops: vec![Op::Cell { sheet: SheetKey(0), at, input: CellInput::Auto("after".into()) }],
        recalc: None,
    };
    let sequenced = Session::submit(&ann, &document, &ann_session, next.to_body().expect("the next set encodes")).expect("the next set is sequenced");
    assert_eq!(sequenced, Sequence(2), "the refusal took no version");

    eprintln!(
        "BIG_CHANGES set_bytes={set_bytes} image_bytes={undo_bytes} frame_limit={FRAME_LIMIT} parts={} per_part={PART} authored_ms={:.1}",
        set_bytes.div_ceil(PART),
        authored.as_secs_f64() * 1000.0,
    );
}

mod big_workbook;
mod health;
mod persistence;
mod rooms;

/// The relay evaluates the set with the proposal's recalculation stamp, so its own document, the
/// author's local replica and a peer joining later agree on volatile formulas and their spills.
#[test]
fn volatile_formulas_agree_on_the_relay_and_both_editors() {
    let (server, document) = start("volatile");
    let ann = RemoteSession::connect(&server.url(), &token("ann", "volatile", Role::Edit, "s-ann"), document.clone()).expect("ann connects");
    let (ann_session, _) = join(&ann, &document, "ann", Join::New);
    let mut ann_replica = Replica::blank("ann", Role::Edit);
    write(&mut ann_replica, &ann, &document, &ann_session, "ann", "A1", "=NOW()");
    write(&mut ann_replica, &ann, &document, &ann_session, "ann", "B1", "=RAND()");
    write(&mut ann_replica, &ann, &document, &ann_session, "ann", "C1", "=RANDBETWEEN(1,1000)");
    write(&mut ann_replica, &ann, &document, &ann_session, "ann", "D1", "=RANDARRAY(2,2)");
    write(&mut ann_replica, &ann, &document, &ann_session, "ann", "F1", "=B1*2");
    assert_eq!(ann_replica.version(), 5);

    // Bob joins after the sets: the relay replays them with their stamps.
    let bob = RemoteSession::connect(&server.url(), &token("bob", "volatile", Role::Edit, "s-bob"), document.clone()).expect("bob connects");
    let (bob_session, tail) = join(&bob, &document, "bob", Join::After(Sequence(0)));
    let mut bob_replica = Replica::blank("bob", Role::Edit);
    bob_replica.apply_entries(&command_tail(&tail)).expect("bob applies the tail");
    assert_eq!(bob_replica.version(), 5);
    let cells = ["A1", "B1", "C1", "D1", "E1", "D2", "E2", "F1"];
    for at in cells {
        let value = ann_replica.value(SheetKey(0), at);
        assert_ne!(value, Some(Value::Empty), "ann computed {at}");
        assert_eq!(value, bob_replica.value(SheetKey(0), at), "the relay replay keeps volatile {at}");
    }

    // Bob edits further; ann catches up from the relay tail and still agrees on the same cells.
    write(&mut bob_replica, &bob, &document, &bob_session, "bob", "G1", "=RAND()");
    let (_, tail) = join(&ann, &document, "ann", Join::After(Sequence(5)));
    ann_replica.apply_entries(&command_tail(&tail)).expect("ann applies bob's tail");
    assert_eq!(ann_replica.version(), 6);
    for at in cells.iter().copied().chain(["G1"]) {
        assert_eq!(ann_replica.value(SheetKey(0), at), bob_replica.value(SheetKey(0), at), "after the new set {at} still agrees");
    }
}
