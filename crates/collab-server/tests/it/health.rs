//! The host's operating surface: `/healthz` and `/metrics` answer a plain GET with the room's
//! journal and store state, its client count, the last durable version and the counters. The cases
//! drive real sessions over the transport and read the same socket a probe and a scrape would.

use std::io::{Read as _, Write as _};
use std::net::TcpStream;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use craft_live::{DocumentId, Join, JoinRequest, Role, Sequence, Session};
use gridcraft_collab_adapter::{CellInput, Op, Origin, Proposal, Replica, SheetKey};
use gridcraft_collab_server::health::VERSION;
use gridcraft_collab_server::{LiveRelay, RemoteSession, Server, command_tail};
use gridcraft_core::CellRef;
use serde_json::Value;

use super::{SECRET, join, token, write};

/// A scratch directory removed when the case ends, so the log a case leaves is the only file
/// under it while it runs.
struct Scratch(PathBuf);

impl Scratch {
    fn new(name: &str) -> Scratch {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!("gridcraft-health-{}-{}-{name}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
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

/// One plain HTTP GET against the relay's listener, the way a probe or a scrape sends it. The
/// answer's status, head and body come back separately so a case can assert both the code and the
/// payload.
fn probe(server: &Server, target: &str) -> (u16, String, String) {
    let url = server.url();
    let authority = url.trim_start_matches("ws://").trim_end_matches('/');
    let mut stream = TcpStream::connect(authority).expect("the relay answers");
    write!(stream, "GET {target} HTTP/1.1\r\nHost: {authority}\r\nConnection: close\r\n\r\n").expect("the probe is sent");
    let mut response = String::new();
    stream.read_to_string(&mut response).expect("the answer is read");
    let (head, body) = response.split_once("\r\n\r\n").expect("a head and a body");
    let status = head
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse().ok())
        .expect("a status code on the first line");
    (status, head.to_owned(), body.to_owned())
}

fn health_of(server: &Server) -> Value {
    let (status, head, body) = probe(server, "/healthz");
    assert!(head.starts_with("HTTP/1.1 "), "the answer is HTTP: {head}");
    assert!(matches!(status, 200 | 503), "a health probe answers 200 or 503: {status}");
    serde_json::from_str(&body).expect("the health body is JSON")
}

/// A durable room with two editors: the health surface reports the journal it retains, the log on
/// disk, the admitted sessions and the counters, and the scrape carries the same numbers.
#[test]
fn the_health_surface_reports_the_room_its_journal_and_its_counters() {
    let scratch = Scratch::new("healthy");
    let document = DocumentId::new("book");
    let relay = LiveRelay::open(scratch.log(), document.clone(), 100).expect("the room opens");
    let server = Server::serve(relay, document.clone(), SECRET.to_vec()).expect("the relay binds");

    let ann = RemoteSession::connect(&server.url(), &token("ann", "book", Role::Edit, "s-ann"), document.clone()).expect("ann connects");
    let (ann_session, _) = join(&ann, &document, "ann", Join::New);
    let mut ann_replica = Replica::blank("ann", Role::Edit);
    write(&mut ann_replica, &ann, &document, &ann_session, "ann", "A1", "1");

    let bob = RemoteSession::connect(&server.url(), &token("bob", "book", Role::Edit, "s-bob"), document.clone()).expect("bob connects");
    let (bob_session, tail) = join(&bob, &document, "bob", Join::After(Sequence(0)));
    let mut bob_replica = Replica::blank("bob", Role::Edit);
    bob_replica.apply_entries(&command_tail(&tail)).expect("bob catches up");
    write(&mut bob_replica, &bob, &document, &bob_session, "bob", "B1", "=A1*2");

    let health = health_of(&server);
    assert_eq!(health["status"], "ok");
    assert_eq!(health["version"], VERSION);
    assert_eq!(health["contract"], "1");
    assert_eq!(health["rooms"], 1, "one relay serves one room");
    assert_eq!(health["clients"], 2, "both editors are still admitted after their writes");
    assert_eq!(health["journal"]["head"], 2);
    assert_eq!(health["journal"]["base"], 0);
    assert_eq!(health["journal"]["entries"], 2);
    assert!(health["journal"]["bytes"].as_u64().expect("a byte count") > 0, "the retained sets have a size");
    assert_eq!(health["store"]["state"], "ok");
    assert_eq!(health["store"]["last_durable_version"], 2, "both acknowledged sets are stored");
    assert_eq!(health["store"]["torn_tail_bytes"], 0);
    let on_disk = std::fs::metadata(scratch.log()).expect("the log exists").len();
    assert_eq!(health["store"]["bytes"].as_u64(), Some(on_disk), "the store reports the file it wrote");
    assert!(on_disk >= health["journal"]["bytes"].as_u64().expect("a byte count"), "the log frames the journal");
    assert_eq!(health["metrics"]["appends"], 2);
    assert_eq!(health["metrics"]["completions"], 2);
    assert_eq!(health["metrics"]["compactions"], 0);
    assert_eq!(health["metrics"]["refusals"], 0);

    let (status, head, metrics) = probe(&server, "/metrics");
    assert_eq!(status, 200);
    assert!(head.contains("text/plain"), "a scrape is plain text: {head}");
    for line in [
        "gridcraft_relay_up 1",
        "gridcraft_relay_rooms 1",
        "gridcraft_relay_clients 2",
        "gridcraft_relay_head_version 2",
        "gridcraft_relay_durable_version 2",
        "gridcraft_relay_store_ok 1",
        "gridcraft_relay_appends_total 2",
        "gridcraft_relay_completions_total 2",
        "gridcraft_relay_refusals_total 0",
    ] {
        assert!(metrics.lines().any(|candidate| candidate == line), "the scrape carries `{line}`:\n{metrics}");
    }
}

/// A room without a log keeps its journal in memory and claims no durability: the health answer
/// says `memory` and a durable version of zero instead of inventing one.
#[test]
fn a_memory_room_reports_no_durable_position() {
    let document = DocumentId::new("book");
    let relay = LiveRelay::new(document.clone(), 100);
    let server = Server::serve(relay, document.clone(), SECRET.to_vec()).expect("the relay binds");
    let ann = RemoteSession::connect(&server.url(), &token("ann", "book", Role::Edit, "s-ann"), document.clone()).expect("ann connects");
    let (ann_session, _) = join(&ann, &document, "ann", Join::New);
    let mut ann_replica = Replica::blank("ann", Role::Edit);
    write(&mut ann_replica, &ann, &document, &ann_session, "ann", "A1", "1");

    let health = health_of(&server);
    assert_eq!(health["status"], "ok", "a memory room never promised durability");
    assert_eq!(health["store"]["state"], "memory");
    assert_eq!(health["store"]["last_durable_version"], 0);
    assert_eq!(health["store"]["bytes"], 0);
    assert_eq!(health["journal"]["head"], 1);
    assert_eq!(health["metrics"]["completions"], 1);
    assert_eq!(health["metrics"]["appends"], 0, "a memory room writes no record");
}

/// A call the relay turns down is a named refusal: it moves no version and the counter reports it,
/// so a room whose clients keep retrying is visible without reading the transport's replies.
#[test]
fn a_refused_call_is_counted_and_moves_no_version() {
    let document = DocumentId::new("book");
    let relay = LiveRelay::new(document.clone(), 100);
    let server = Server::serve(relay, document.clone(), SECRET.to_vec()).expect("the relay binds");
    let ann = RemoteSession::connect(&server.url(), &token("ann", "book", Role::Edit, "s-ann"), document.clone()).expect("ann connects");
    let (ann_session, _) = join(&ann, &document, "ann", Join::New);

    // A client that submits without the change scope is refused with `lock_required`: the set was
    // never sequenced, so the journal stays at zero.
    let proposal = Proposal {
        actor: "ann".into(),
        origin: Origin::Edit,
        ops: vec![Op::Cell { sheet: SheetKey(0), at: CellRef::new(0, 0), input: CellInput::Auto("1".into()) }],
        recalc: None,
    };
    let refused = Session::submit(&ann, &document, &ann_session, proposal.to_body().expect("the set encodes"));
    assert!(refused.is_err(), "a set outside its scope is refused");

    let health = health_of(&server);
    assert_eq!(health["journal"]["head"], 0, "the refusal took no version");
    assert_eq!(health["store"]["last_durable_version"], 0);
    assert_eq!(health["metrics"]["refusals"], 1);
    assert_eq!(health["metrics"]["completions"], 0);
}

/// A log that changes under the room is a store refusal: the next append is declined by name, no
/// version the client hears is lost, the health surface turns `degraded` with a 503 and the room
/// keeps serving reads. A restart on the same file drops the foreign tail and comes back healthy.
#[test]
fn a_log_that_changes_under_the_room_degrades_it_and_refuses_writes() {
    let scratch = Scratch::new("degraded");
    let document = DocumentId::new("book");
    let locked = {
        let relay = LiveRelay::open(scratch.log(), document.clone(), 100).expect("the room opens");
        let server = Server::serve(relay, document.clone(), SECRET.to_vec()).expect("the relay binds");
        let ann = RemoteSession::connect(&server.url(), &token("ann", "book", Role::Edit, "s-ann"), document.clone()).expect("ann connects");
        let (ann_session, _) = join(&ann, &document, "ann", Join::New);
        let mut ann_replica = Replica::blank("ann", Role::Edit);
        write(&mut ann_replica, &ann, &document, &ann_session, "ann", "A1", "1");

        // A writer the relay does not know about leaves bytes after the acknowledged record.
        let written = std::fs::metadata(scratch.log()).expect("the log exists").len();
        let mut foreign = std::fs::OpenOptions::new().append(true).open(scratch.log()).expect("the log opens for the foreign writer");
        foreign.write_all(b"GCRL-foreign").expect("a foreign tail lands");
        drop(foreign);

        let refused = ann_replica.submit(
            &ann,
            &document,
            &ann_session,
            "ann",
            vec![Op::Cell { sheet: SheetKey(0), at: CellRef::new(1, 0), input: CellInput::Auto("2".into()) }],
        );
        assert!(refused.is_err(), "the room refuses a set it cannot store");

        let health = health_of(&server);
        assert_eq!(health["status"], "degraded");
        assert_eq!(health["store"]["state"], "broken");
        assert!(health["store"]["reason"].is_string(), "the refusal names why the log stopped");
        assert_eq!(health["store"]["last_durable_version"], 1, "the acknowledged set is still durable");
        assert_eq!(health["store"]["bytes"].as_u64(), Some(written), "the store reports what it itself wrote");
        assert_eq!(health["journal"]["head"], 1, "the refused set moved no version");
        assert!(health["metrics"]["refusals"].as_u64().expect("a count") >= 1, "the refusal is counted");

        let (status, _, metrics) = probe(&server, "/metrics");
        assert_eq!(status, 200, "the scrape keeps answering while the room is degraded");
        assert!(metrics.contains("gridcraft_relay_store_ok 0"), "the broken log shows in the scrape:\n{metrics}");
        assert!(metrics.contains("gridcraft_relay_up 0"), "a broken room is not up:\n{metrics}");
        written
    };

    // The host restarts on the same file: the foreign bytes were never a version, so the room
    // comes back at the acknowledged set, reports the torn tail and takes writes again.
    let relay = LiveRelay::open(scratch.log(), document.clone(), 100).expect("the torn log reopens");
    let server = Server::serve(relay, document.clone(), SECRET.to_vec()).expect("the restarted relay binds");
    let health = health_of(&server);
    assert_eq!(health["status"], "ok");
    assert_eq!(health["store"]["state"], "ok");
    assert_eq!(health["store"]["last_durable_version"], 1);
    assert_eq!(health["journal"]["head"], 1);
    assert_eq!(health["store"]["torn_tail_bytes"], 12, "the foreign tail is reported, not replayed");
    assert!(health["store"]["bytes"].as_u64().expect("a byte count") <= locked, "the rewritten log is the acknowledged prefix");
}

/// A host that died between writes leaves an incomplete record: the room opens on the acknowledged
/// prefix, the health surface reports the bytes it dropped and the post-restart counters start
/// clean while the durable version bridges the restart.
#[test]
fn a_torn_tail_is_reported_after_a_restart() {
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
    let kept = complete.len() as u64;
    std::fs::write(scratch.log(), [complete, b"GCRL-half-a-record".to_vec()].concat()).expect("a torn tail is planted");

    let relay = LiveRelay::open(scratch.log(), document.clone(), 100).expect("the torn room reopens");
    let server = Server::serve(relay, document.clone(), SECRET.to_vec()).expect("the relay binds");
    let health = health_of(&server);
    assert_eq!(health["status"], "ok", "a torn tail costs nothing acknowledged");
    assert_eq!(health["store"]["state"], "ok");
    assert_eq!(health["store"]["last_durable_version"], 2, "the acknowledged history is intact");
    assert_eq!(health["journal"]["head"], 2);
    assert_eq!(health["store"]["torn_tail_bytes"], 18, "the dropped bytes are reported");
    assert_eq!(health["store"]["bytes"].as_u64(), Some(kept), "the log was rewritten to the acknowledged prefix");
    assert_eq!(health["metrics"]["appends"], 0, "the post-restart counters start clean");
}
