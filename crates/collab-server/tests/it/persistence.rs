//! RFC-0020 conformance guarantees 2 and 3: a sequenced set is durable and the counter outlives
//! the process, so a restart loses nothing that was acknowledged and a reopened room reads its
//! join sequence from the stored counter instead of a fresh zero. These cases restart a host and
//! reopen the room on the same file, once through the transport and once on a compacted journal.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use craft_live::{Body, DocumentId, Join, JoinRequest, Presence, ReplicaId, Role, Scope, Sequence, Session, Texts};
use gridcraft_collab_adapter::{CHANGE_SCOPE, CellInput, Op, Origin, Proposal, Replica, SheetKey, Snapshot, TextDraft, cell_text_id};
use gridcraft_collab_server::{LiveRelay, RemoteSession, Rooms, Server, command_tail};
use gridcraft_core::CellRef;

use super::{SECRET, join, token, write};

/// Install a restored tail on a fresh peer. A snapshot above one part arrives as `GCSP` parts that
/// keep the base version, so they are assembled before the adapter sees one entry; the sets after
/// it apply in order.
fn install(tail: &[craft_live::Entry]) -> (Replica, usize) {
    let mut replica = Replica::blank("late", Role::Edit);
    let mut parts: Vec<Vec<u8>> = Vec::new();
    let mut index = 0;
    let mut count = 0;
    while let Some(entry) = tail.get(index) {
        let Body::Frame(frame) = &entry.body else { break };
        let bytes = frame.bytes();
        if !bytes.starts_with(b"GCSP") {
            break;
        }
        count = u32::from_be_bytes(bytes[16..20].try_into().expect("a part header")) as usize;
        parts.push(bytes[20..].to_vec());
        index += 1;
        if parts.len() == count {
            replica.apply_snapshot(Snapshot::decode(&parts.concat()).expect("the assembled parts are a snapshot")).expect("the snapshot installs");
            break;
        }
    }
    replica.apply_entries(&command_tail(&tail[index..])).expect("the restored sets apply");
    (replica, count)
}

/// A scratch directory removed when the case ends, so the log a restart reads is the only file a
/// case leaves behind while it runs.
struct Scratch(PathBuf);

impl Scratch {
    fn new(name: &str) -> Scratch {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!("gridcraft-relay-{}-{}-{name}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
        std::fs::create_dir_all(&dir).expect("a scratch directory");
        Scratch(dir)
    }

    fn log(&self) -> PathBuf {
        self.0.join("room.log")
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A host stops and a new one opens the room on the same log: the counter, the journal and the
/// document come back, a joiner below the head receives the tail the old host served, and the next
/// set lands on the stored counter rather than on a fresh zero.
#[test]
fn a_room_survives_a_restart_with_its_counter_and_tail() {
    let scratch = Scratch::new("restart");
    let document = DocumentId::new("book");
    let expected;
    {
        let relay = LiveRelay::open(scratch.log(), document.clone(), 100).expect("the room opens");
        let server = Server::serve(relay, document.clone(), SECRET.to_vec()).expect("the relay binds");
        let ann = RemoteSession::connect(&server.url(), &token("ann", "book", Role::Edit, "s-ann"), document.clone()).expect("ann connects");
        let (ann_session, _) = join(&ann, &document, "ann", Join::New);
        let mut ann_replica = Replica::blank("ann", Role::Edit);
        write(&mut ann_replica, &ann, &document, &ann_session, "ann", "A1", "1");
        write(&mut ann_replica, &ann, &document, &ann_session, "ann", "B1", "=A1*2");

        let bob = RemoteSession::connect(&server.url(), &token("bob", "book", Role::Edit, "s-bob"), document.clone()).expect("bob connects");
        let (bob_session, tail) = join(&bob, &document, "bob", Join::After(Sequence(0)));
        let mut bob_replica = Replica::blank("bob", Role::Edit);
        bob_replica.apply_entries(&command_tail(&tail)).expect("bob catches up");
        write(&mut bob_replica, &bob, &document, &bob_session, "bob", "A2", "3");
        expected = bob_replica.commit().expect("the room commits");
    }

    let relay = LiveRelay::open(scratch.log(), document.clone(), 100).expect("the room reopens on its log");
    let server = Server::serve(relay, document.clone(), SECRET.to_vec()).expect("the restarted relay binds");
    let carol = RemoteSession::connect(&server.url(), &token("carol", "book", Role::Edit, "s-carol"), document.clone()).expect("carol connects");
    let (carol_session, tail) = join(&carol, &document, "carol", Join::After(Sequence(0)));
    assert_eq!(tail.len(), 3, "the restarted room serves every set the old host acknowledged");
    let mut carol_replica = Replica::blank("carol", Role::Edit);
    carol_replica.apply_entries(&command_tail(&tail)).expect("carol applies the restored journal");
    assert_eq!(carol_replica.version(), 3);
    assert_eq!(carol_replica.commit().expect("the restored room commits"), expected, "the workbook and its keys came back");

    let (_, late) = join(&carol, &document, "late", Join::After(Sequence(2)));
    assert_eq!(late.len(), 1, "a peer that heard two versions resumes at exactly the third");

    let set = carol_replica
        .submit(
            &carol,
            &document,
            &carol_session,
            "carol",
            vec![Op::Cell { sheet: SheetKey(0), at: CellRef::new(2, 0), input: CellInput::Auto("4".into()) }],
        )
        .expect("the restarted room sequences the next set");
    assert_eq!(set.version, 4, "the counter survived the restart instead of starting over");
}

/// A journal that compacted before the restart reopens on its snapshot and the retained tail: a
/// peer below the compaction point gets the snapshot followed by the retained sets, a peer at the
/// compaction point gets only the tail, and both land on the same workbook — the restart from the
/// snapshot is the journal replay the old host performed.
#[test]
fn a_compacted_room_reopens_on_its_snapshot_and_retained_tail() {
    let scratch = Scratch::new("compacted");
    let document = DocumentId::new("book");
    let expected;
    {
        let relay = LiveRelay::open(scratch.log(), document.clone(), 2).expect("the room opens");
        let joined = Session::join(&relay, &document, &JoinRequest { display: "seed".into(), role: Role::Edit, resume: Join::New })
            .expect("the relay admits the seed");
        let mut seed = Replica::blank("seed", Role::Edit);
        for (row, value) in ["1", "2", "3", "4", "5"].into_iter().enumerate() {
            let ops = vec![Op::Cell { sheet: SheetKey(0), at: CellRef::new(row as u32, 0), input: CellInput::Auto(value.into()) }];
            seed.submit(&relay, &document, &joined.session, "seed", ops).expect("the room sequences the set");
        }
        expected = seed.commit().expect("the room commits");
        let health = relay.health();
        assert_eq!((health.journal.base, health.journal.entries, health.journal.head), (3, 2, 5), "compaction starts at the threshold");
        assert_eq!(health.store.last_durable_version, 5, "the snapshot and the durable tail agree on the head");
    }

    let relay = LiveRelay::open(scratch.log(), document.clone(), 2).expect("the compacted room reopens");
    let health = relay.health();
    assert_eq!((health.journal.base, health.journal.entries, health.journal.head), (3, 2, 5), "the snapshot kept its version and the tail its own");
    assert_eq!(health.store.last_durable_version, 5, "the reopened room continues from the stored version");
    let below = Session::join(&relay, &document, &JoinRequest { display: "late".into(), role: Role::Edit, resume: Join::After(Sequence(0)) })
        .expect("the relay admits a peer below the compaction point");
    assert_eq!(below.sequence, Sequence(5), "the restored head is the stored counter");
    let mut late = Replica::blank("late", Role::Edit);
    late.apply_entries(&command_tail(&below.tail)).expect("the snapshot and the retained sets apply");
    assert_eq!(late.version(), 5);
    assert_eq!(late.commit().expect("the restored room commits"), expected, "the compacted snapshot and its tail agree");

    let at_point = Session::join(&relay, &document, &JoinRequest { display: "point".into(), role: Role::Edit, resume: Join::After(Sequence(3)) })
        .expect("the relay admits a peer at the compaction point");
    assert_eq!(at_point.tail.len(), 2, "a peer at the compaction point needs only the retained sets");

    let refreshed = Session::join(&relay, &document, &JoinRequest { display: "next".into(), role: Role::Edit, resume: Join::New })
        .expect("the relay admits a fresh peer");
    let mut next = Replica::blank("next", Role::Edit);
    assert_eq!(next.version(), 0, "a fresh peer starts empty");
    next.apply_entries(&command_tail(&refreshed.tail)).expect("a fresh peer catches up from the stored snapshot");
    assert_eq!(next.version(), 5, "the reopened room's snapshot pairs with its version");
}

/// A host that died between writes leaves an incomplete last record. Only complete, verified
/// records count, so the room comes back at the last acknowledged version, the torn bytes are
/// dropped, and the next set continues the sequence.
#[test]
fn a_torn_log_tail_costs_nothing_acknowledged() {
    let scratch = Scratch::new("torn");
    let document = DocumentId::new("book");
    {
        let relay = LiveRelay::open(scratch.log(), document.clone(), 100).expect("the room opens");
        let joined = Session::join(&relay, &document, &JoinRequest { display: "seed".into(), role: Role::Edit, resume: Join::New })
            .expect("the relay admits the seed");
        let mut seed = Replica::blank("seed", Role::Edit);
        for (row, value) in ["1", "2"].into_iter().enumerate() {
            let ops = vec![Op::Cell { sheet: SheetKey(0), at: CellRef::new(row as u32, 0), input: CellInput::Auto(value.into()) }];
            seed.submit(&relay, &document, &joined.session, "seed", ops).expect("the room sequences the set");
        }
    }
    let complete = std::fs::read(scratch.log()).expect("the log reads");
    std::fs::write(scratch.log(), [complete, b"GCRL-half-a-record".to_vec()].concat()).expect("a torn tail is planted");

    let relay = LiveRelay::open(scratch.log(), document.clone(), 100).expect("the torn room reopens");
    let joined = Session::join(&relay, &document, &JoinRequest { display: "seed".into(), role: Role::Edit, resume: Join::After(Sequence(0)) })
        .expect("the relay admits the seed");
    assert_eq!(joined.sequence, Sequence(2), "the torn record was never acknowledged");
    assert_eq!(joined.tail.len(), 2);
    let mut seed = Replica::blank("seed", Role::Edit);
    seed.apply_entries(&command_tail(&joined.tail)).expect("the acknowledged sets apply");
    let set = seed
        .submit(
            &relay,
            &document,
            &joined.session,
            "seed",
            vec![Op::Cell { sheet: SheetKey(0), at: CellRef::new(2, 0), input: CellInput::Auto("3".into()) }],
        )
        .expect("the room takes the next set");
    assert_eq!(set.version, 3, "the sequence continues where the acknowledged log ended");
}

/// A log belongs to one room: a second document id on the same file is refused rather than served
/// with another room's counter.
#[test]
fn a_log_serves_one_room() {
    let scratch = Scratch::new("room");
    LiveRelay::open(scratch.log(), DocumentId::new("book"), 100).expect("the room opens");
    let refused = LiveRelay::open(scratch.log(), DocumentId::new("other"), 100);
    assert!(refused.is_err(), "a log cannot serve two rooms");
}

/// A room reopened on its log returns the lock-free texts its two clients wrote, at the version it
/// acknowledged, and a chunked submission repeated under the same name after the restart answers
/// the version the set already took instead of applying it a second time.
#[test]
fn texts_and_a_repeated_submission_survive_a_restart() {
    let scratch = Scratch::new("texts");
    let document = DocumentId::new("book");
    let text = cell_text_id(SheetKey(0), CellRef::parse("A1").expect("a cell address"));
    let body = Proposal {
        actor: "ann".into(),
        origin: Origin::Edit,
        ops: vec![Op::Cell {
            sheet: SheetKey(0),
            at: CellRef::parse("B1").expect("a cell address"),
            input: CellInput::Auto("=".to_owned() + &"1+".repeat(40) + "1"),
        }],
        recalc: None,
    }
    .to_body()
    .expect("the proposal encodes");
    let chunk = 16;
    let landed;
    {
        let relay = LiveRelay::open(scratch.log(), document.clone(), 100).expect("the room opens");
        let server = Server::serve(relay, document.clone(), SECRET.to_vec()).expect("the relay binds");
        let ann = RemoteSession::connect(&server.url(), &token("ann", "book", Role::Edit, "s-ann"), document.clone()).expect("ann connects");
        let (ann_session, _) = join(&ann, &document, "ann", Join::New);
        let bob = RemoteSession::connect(&server.url(), &token("bob", "book", Role::Edit, "s-bob"), document.clone()).expect("bob connects");
        let (bob_session, _) = join(&bob, &document, "bob", Join::After(Sequence(0)));

        Texts::create(&ann, &document, &text).expect("ann creates the text");
        let mut left = TextDraft::new(text.clone(), ReplicaId(1));
        for op in &left.append("hello ") {
            Texts::apply(&ann, &document, &text, op).expect("ann merges her run");
        }
        let mut right = TextDraft::new(text.clone(), ReplicaId(2));
        for op in &right.append("world") {
            Texts::apply(&bob, &document, &text, op).expect("bob merges his run into the same text");
        }
        assert_eq!(Texts::text(&bob, &document, &text).expect("the text reads"), "hello world", "both clients' runs are one text");

        Session::acquire(&ann, &document, &ann_session, &Scope::new(CHANGE_SCOPE), 5_000).expect("the change scope is locked");
        landed = ann
            .submit_in_parts(&document, &ann_session, body.clone(), chunk, None)
            .expect("the chunked set completes")
            .expect("the set took a version");
        assert_eq!(landed, Sequence(1), "the set landed on the first version");
        assert_eq!(bob.subscribe(&document, &bob_session, Sequence(0)).expect("bob reads the tail").len(), 1);
    }

    let relay = LiveRelay::open(scratch.log(), document.clone(), 100).expect("the room reopens on its log");
    let health = relay.health();
    assert_eq!(health.texts, 1, "the text came back from the log");
    assert_eq!(health.journal.head, 1, "the acknowledgment and the texts agree after the restart");
    let server = Server::serve(relay, document.clone(), SECRET.to_vec()).expect("the restarted relay binds");
    let ann = RemoteSession::connect(&server.url(), &token("ann", "book", Role::Edit, "s-ann"), document.clone()).expect("ann reconnects");
    let (ann_session, tail) = join(&ann, &document, "ann", Join::After(Sequence(0)));
    assert_eq!(tail.len(), 1, "the set came back with its version");
    assert_eq!(Texts::text(&ann, &document, &text).expect("the text reads"), "hello world", "the same text in the same version");

    // The same submission under the same name is answered with the version it already took, with
    // no lock taken after the restart and no version moved.
    let repeated = ann.submit_in_parts(&document, &ann_session, body, chunk, None).expect("a retry is answered");
    assert_eq!(repeated, Some(landed), "the retry answers the version the set already took");
    let bob = RemoteSession::connect(&server.url(), &token("bob", "book", Role::Edit, "s-bob"), document.clone()).expect("bob reconnects");
    let (bob_session, _) = join(&bob, &document, "bob", Join::After(Sequence(1)));
    assert!(bob.subscribe(&document, &bob_session, Sequence(1)).expect("bob subscribes").is_empty(), "the retry moved no version");

    // A genuinely new set still lands on the restored counter rather than on the retry's version.
    let fresh = Proposal {
        actor: "bob".into(),
        origin: Origin::Edit,
        ops: vec![Op::Cell { sheet: SheetKey(0), at: CellRef::parse("A2").expect("a cell address"), input: CellInput::Auto("2".into()) }],
        recalc: None,
    }
    .to_body()
    .expect("the proposal encodes");
    Session::acquire(&bob, &document, &bob_session, &Scope::new(CHANGE_SCOPE), 5_000).expect("bob locks the change scope");
    let next = bob.submit_in_parts(&document, &bob_session, fresh, chunk, None).expect("the new set completes");
    assert_eq!(next, Some(Sequence(2)), "the counter continued past the restored version");
}

/// A compaction rewrite carries the text records and the finished names the contract does not
/// version: after the restart the text reads back and a retry of the evicted set is still a no-op.
#[test]
fn a_compaction_keeps_the_texts_and_the_finished_names() {
    let scratch = Scratch::new("compacted-texts");
    let document = DocumentId::new("book");
    let text = cell_text_id(SheetKey(0), CellRef::parse("C1").expect("a cell address"));
    let first = Proposal {
        actor: "ann".into(),
        origin: Origin::Edit,
        ops: vec![Op::Cell { sheet: SheetKey(0), at: CellRef::parse("A1").expect("a cell address"), input: CellInput::Auto("1+".repeat(40) + "1") }],
        recalc: None,
    }
    .to_body()
    .expect("the proposal encodes");
    let chunk = 16;
    {
        let relay = LiveRelay::open(scratch.log(), document.clone(), 1).expect("the room opens");
        let server = Server::serve(relay, document.clone(), SECRET.to_vec()).expect("the relay binds");
        let ann = RemoteSession::connect(&server.url(), &token("ann", "book", Role::Edit, "s-ann"), document.clone()).expect("ann connects");
        let (ann_session, _) = join(&ann, &document, "ann", Join::New);
        Texts::create(&ann, &document, &text).expect("the text is created");
        for op in &TextDraft::new(text.clone(), ReplicaId(1)).append("note") {
            Texts::apply(&ann, &document, &text, op).expect("the op merges");
        }
        Session::acquire(&ann, &document, &ann_session, &Scope::new(CHANGE_SCOPE), 5_000).expect("the change scope is locked");
        let landed = ann.submit_in_parts(&document, &ann_session, first.clone(), chunk, None).expect("the first set lands");
        assert_eq!(landed, Some(Sequence(1)));
        // A second set compacts the journal past the first, so the log the room leaves behind is a
        // snapshot, the name of the evicted set and the text records.
        Session::acquire(&ann, &document, &ann_session, &Scope::new(CHANGE_SCOPE), 5_000).expect("the second set locks");
        let second = Proposal {
            actor: "ann".into(),
            origin: Origin::Edit,
            ops: vec![Op::Cell { sheet: SheetKey(0), at: CellRef::parse("B1").expect("a cell address"), input: CellInput::Auto("2".into()) }],
            recalc: None,
        }
        .to_body()
        .expect("the proposal encodes");
        assert_eq!(ann.submit_in_parts(&document, &ann_session, second, chunk, None).expect("the second set lands"), Some(Sequence(2)));
    }

    let relay = LiveRelay::open(scratch.log(), document.clone(), 1).expect("the compacted room reopens");
    assert_eq!(relay.health().texts, 1, "the text survived the compaction rewrite");
    assert_eq!(relay.health().journal.base, 1, "the compaction point came back");
    let server = Server::serve(relay, document.clone(), SECRET.to_vec()).expect("the restarted relay binds");
    let ann = RemoteSession::connect(&server.url(), &token("ann", "book", Role::Edit, "s-ann"), document.clone()).expect("ann reconnects");
    let (ann_session, _) = join(&ann, &document, "ann", Join::After(Sequence(2)));
    assert_eq!(Texts::text(&ann, &document, &text).expect("the text reads"), "note", "the text reads the same after the rewrite");
    let repeated = ann.submit_in_parts(&document, &ann_session, first, chunk, None).expect("a retry of the evicted set is answered");
    assert_eq!(repeated, Some(Sequence(1)), "the name outlived the set it named");
    let bob = RemoteSession::connect(&server.url(), &token("bob", "book", Role::Edit, "s-bob"), document.clone()).expect("bob connects");
    let (bob_session, _) = join(&bob, &document, "bob", Join::After(Sequence(2)));
    assert!(bob.subscribe(&document, &bob_session, Sequence(2)).expect("bob subscribes").is_empty(), "the retry moved no version");
}

/// Unloading an idle room is not deleting it: the TTL drops the registry's handle, the log stays on
/// disk, and a host that opens the same path again finds the same journal and counter.
#[test]
fn an_idle_room_keeps_its_log_across_a_reap() {
    let scratch = Scratch::new("reap");
    let document = DocumentId::new("book");
    {
        let rooms = Rooms::new();
        let relay = Arc::new(LiveRelay::open(scratch.log(), document.clone(), 100).expect("the room opens"));
        rooms.insert("book", relay.clone());
        let joined = Session::join(&*relay, &document, &JoinRequest { display: "seed".into(), role: Role::Edit, resume: Join::New })
            .expect("the relay admits the seed");
        let mut seed = Replica::blank("seed", Role::Edit);
        let ops = vec![Op::Cell { sheet: SheetKey(0), at: CellRef::new(0, 0), input: CellInput::Auto("1".into()) }];
        seed.submit(&*relay, &document, &joined.session, "seed", ops).expect("the room sequences the set");
        assert!(rooms.reap(1_000, 1_000).is_empty(), "a room seen empty for the first time only starts its clock");
        assert_eq!(rooms.reap(2_000, 1_000), vec!["book".to_owned()], "the empty room is unloaded after its TTL");
        assert!(rooms.is_empty(), "the listener serves no room now");
    }

    let relay = LiveRelay::open(scratch.log(), document.clone(), 100).expect("the log outlived the unloaded room");
    assert_eq!(relay.health().journal.head, 1, "the unloaded room kept its journal");
    let joined = Session::join(&relay, &document, &JoinRequest { display: "late".into(), role: Role::Edit, resume: Join::After(Sequence(0)) })
        .expect("the reopened room admits a peer");
    let mut late = Replica::blank("late", Role::Edit);
    late.apply_entries(&command_tail(&joined.tail)).expect("the restored set applies");
    assert_eq!(late.version(), 1);
}

/// Presence is ephemeral by contract, so a restart drops it rather than restoring a stale cursor:
/// a client that rejoins the restored room republishes, its peer reads the fresh value, and no
/// version moves — the version the log restored is the one the room still answers.
#[test]
fn presence_is_rebuilt_after_a_restart_without_moving_the_restored_version() {
    let scratch = Scratch::new("presence");
    let document = DocumentId::new("book");
    {
        let relay = LiveRelay::open(scratch.log(), document.clone(), 100).expect("the room opens");
        let server = Server::serve(relay, document.clone(), SECRET.to_vec()).expect("the relay binds");
        let ann = RemoteSession::connect(&server.url(), &token("ann", "book", Role::Edit, "s-ann"), document.clone()).expect("ann connects");
        let (ann_session, _) = join(&ann, &document, "ann", Join::New);
        Presence::publish(&ann, &document, &ann_session, "cursor", b"A1".to_vec()).expect("ann publishes");
    }

    let relay = LiveRelay::open(scratch.log(), document.clone(), 100).expect("the room reopens");
    assert_eq!(relay.health().journal.head, 0, "presence was never a version");
    let server = Server::serve(relay, document.clone(), SECRET.to_vec()).expect("the restarted relay binds");
    let ann = RemoteSession::connect(&server.url(), &token("ann", "book", Role::Edit, "s-ann"), document.clone()).expect("ann rejoins");
    let (ann_session, _) = join(&ann, &document, "ann", Join::New);
    Presence::publish(&ann, &document, &ann_session, "cursor", b"B2".to_vec()).expect("the rejoined client republishes");
    let bob = RemoteSession::connect(&server.url(), &token("bob", "book", Role::Edit, "s-bob"), document.clone()).expect("bob connects");
    let (_, tail) = join(&bob, &document, "bob", Join::After(Sequence(0)));
    assert!(tail.is_empty(), "no set was authored after the restore");
    let peers = Presence::snapshot(&bob, &document).expect("bob reads the room");
    assert_eq!(peers.len(), 1, "the restored room carries the republished presence, not the stale one");
    assert_eq!(peers[0].payload, b"B2", "the value is the one ann republished");
}

/// The restart measured on a room whose compacted snapshot is a real workbook rather than a test
/// stub: the store writes the snapshot, the host stops, and the reopened room installs it and
/// serves the retained tail. Env-gated like the adapter's big-workbook case.
#[test]
#[allow(clippy::disallowed_methods)] // a native-only measurement: the clock is read off wasm
fn a_big_compacted_room_restores_from_its_log() {
    if std::env::var("CRAFT_BIG_WORKBOOK").as_deref() != Ok("1") {
        eprintln!("skipped the durable big-workbook restart; set CRAFT_BIG_WORKBOOK=1 to measure it");
        return;
    }
    const ROWS: u32 = 10_000;
    const COLS: u32 = 3;
    const PAD: usize = 600;

    let scratch = Scratch::new("big");
    let document = DocumentId::new("bigbook");
    let committed;
    let stored_at;
    {
        let relay = LiveRelay::open(scratch.log(), document.clone(), 1).expect("the big room opens");
        let joined = Session::join(&relay, &document, &JoinRequest { display: "seed".into(), role: Role::Edit, resume: Join::New })
            .expect("the relay admits the seed");
        let mut seed = Replica::blank("seed", Role::Edit);
        let text = |row: u32, col: u32| format!("r{row}c{col}-{}", "x".repeat(PAD));
        let seed_ops: Vec<Op> = (0..ROWS)
            .flat_map(|row| {
                (0..COLS).map(move |col| Op::Cell { sheet: SheetKey(0), at: CellRef::new(row, col), input: CellInput::Auto(text(row, col)) })
            })
            .collect();
        seed.submit(&relay, &document, &joined.session, "seed", seed_ops).expect("the big set is sequenced");
        // A second set moves the compaction point above the big one, so the snapshot written to
        // the log is the whole workbook.
        let small = vec![Op::Cell { sheet: SheetKey(0), at: CellRef::new(ROWS + 4, 0), input: CellInput::Auto("after".into()) }];
        seed.submit(&relay, &document, &joined.session, "seed", small).expect("the room moves past the big set");
        committed = seed.commit().expect("the room commits");
        stored_at = std::fs::metadata(scratch.log()).expect("the log exists").len();
    }
    assert!(stored_at > 4 * 1024 * 1024, "the stored snapshot is a real workbook, not a stub: {stored_at}");

    let started = std::time::Instant::now();
    let relay = LiveRelay::open(scratch.log(), document.clone(), 1).expect("the big room reopens");
    let restored = started.elapsed();
    let joined = Session::join(&relay, &document, &JoinRequest { display: "late".into(), role: Role::Edit, resume: Join::After(Sequence(0)) })
        .expect("the relay admits the late peer");
    let (late, snapshot_parts) = install(&joined.tail);
    assert_eq!(late.version(), 2);
    assert_eq!(late.commit().expect("the restored room commits"), committed, "the reopened room serves the committed workbook");

    eprintln!(
        "RESTART cells={} log_bytes={stored_at} snapshot_parts={snapshot_parts} restore_ms={:.1}",
        ROWS * COLS,
        restored.as_secs_f64() * 1000.0,
    );
}
