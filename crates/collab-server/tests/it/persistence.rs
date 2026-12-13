//! RFC-0020 conformance guarantees 2 and 3: a sequenced set is durable and the counter outlives
//! the process, so a restart loses nothing that was acknowledged and a reopened room reads its
//! join sequence from the stored counter instead of a fresh zero. These cases restart a host and
//! reopen the room on the same file, once through the transport and once on a compacted journal.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use craft_live::{Body, DocumentId, Join, JoinRequest, Role, Sequence, Session};
use gridcraft_collab_adapter::{CellInput, Op, Replica, SheetKey, Snapshot};
use gridcraft_collab_server::{LiveRelay, RemoteSession, Server, command_tail};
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
/// compaction point gets only the tail, and both land on the same workbook.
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
    }

    let relay = LiveRelay::open(scratch.log(), document.clone(), 2).expect("the compacted room reopens");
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
