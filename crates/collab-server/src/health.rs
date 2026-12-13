//! What a host and an operator can see: the room's health and its counters.
//!
//! RFC-0020 makes the relay the room's authority, so the host that runs it needs an answer without
//! a client: is the room taking writes, where is its journal, is the log behind it intact, and how
//! much work has it done. `/healthz` answers a plain `GET` with JSON — the crate and contract
//! versions, the room and client counts, the journal and store state and the last version a client
//! was told was durable. `/metrics` renders the same counters in the Prometheus text format, for a
//! scrape that does not want to parse JSON.
//!
//! Both routes are answered before the WebSocket upgrade, need no token (`TASK.md` §7 asks for a
//! healthcheck; the transport's JWT gate is for edits), and never carry cell content, a token or a
//! secret: the store's failure reason is the only free text, and it names a path and an I/O error.
//!
//! ```
//! use gridcraft_collab_server::health::{Counters, Health, JournalHealth, Status, StoreHealth, StoreState};
//!
//! let health = Health {
//!     version: "0.1.0",
//!     contract: "1",
//!     rooms: 1,
//!     clients: 2,
//!     texts: 3,
//!     journal: JournalHealth { head: 7, base: 6, entries: 1, bytes: 480 },
//!     store: StoreHealth { state: StoreState::Ok, last_durable_version: 7, bytes: 1_024, torn_tail_bytes: 0, reason: None },
//!     counters: Counters { appends: 7, completions: 7, snapshots: 0, compactions: 1, refusals: 0 },
//! };
//! let reply = gridcraft_collab_server::health::answer(&health, "GET", "/healthz").expect("a health probe");
//! assert_eq!(reply.status, 200);
//! assert!(reply.body.contains("\"last_durable_version\":7"));
//! assert_eq!(health.status(), Status::Ok);
//! ```

use std::fmt::Write as _;

use serde_json::{Value, json};

/// The cabinet contract version this relay answers under (`INTEGRATION.md` §4: contract `"1"`).
pub const CONTRACT_VERSION: &str = "1";

/// The crate version the running relay was built from.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Whether the room can take new writes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    /// The room takes writes; its log, if it has one, is intact.
    Ok,
    /// The room refuses writes until the host restarts it on the last stored version.
    Degraded,
}

impl Status {
    /// The name the health JSON prints.
    pub fn as_str(self) -> &'static str {
        match self {
            Status::Ok => "ok",
            Status::Degraded => "degraded",
        }
    }
}

/// What the room's log is: absent (an in-memory room), standing, or refusing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StoreState {
    /// The room keeps its journal in memory and claims no durability.
    Memory,
    /// The log opens, verifies and takes appends.
    Ok,
    /// A write failed; the room refuses every later write until a restart.
    Broken,
}

impl StoreState {
    /// The name the health JSON prints.
    pub fn as_str(self) -> &'static str {
        match self {
            StoreState::Memory => "memory",
            StoreState::Ok => "ok",
            StoreState::Broken => "broken",
        }
    }
}

/// The durable log behind the journal.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StoreHealth {
    /// Whether there is a log and whether it still takes writes.
    pub state: StoreState,
    /// The last version a client was told was stored; a restart replays to it.
    pub last_durable_version: u64,
    /// The log's byte length, header and records together; `0` for a memory room.
    pub bytes: u64,
    /// Bytes the reader dropped when the room opened because they were not a complete record.
    pub torn_tail_bytes: u64,
    /// Why the log stopped taking writes, when it did.
    pub reason: Option<String>,
}

/// The retained feed and the compaction point.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct JournalHealth {
    /// The newest sequenced version.
    pub head: u64,
    /// The version the journal was last compacted at; the oldest entry is `base + 1`.
    pub base: u64,
    /// How many change sets the journal retains.
    pub entries: usize,
    /// How many bytes those sets encode to, so the retained tail's size is visible.
    pub bytes: u64,
}

/// Counters since the room was opened. They are monotonic and reset with the process: a restart
/// starts a fresh set, and `store.last_durable_version` is the bridge across it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Counters {
    /// Durable records written; `0` for a memory room.
    pub appends: u64,
    /// Change sets that took a version.
    pub completions: u64,
    /// Snapshot images served to a client below the compaction point.
    pub snapshots: u64,
    /// Journal compactions, each of which rewrites the log.
    pub compactions: u64,
    /// Calls the transport answered with a named error.
    pub refusals: u64,
}

/// Everything `/healthz` and `/metrics` report.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Health {
    /// The crate version.
    pub version: &'static str,
    /// The cabinet contract version.
    pub contract: &'static str,
    /// How many rooms this relay serves (one).
    pub rooms: usize,
    /// How many sessions are admitted: a closed socket keeps its session, so this counts peers
    /// that may resume, not open sockets.
    pub clients: usize,
    /// How many texts the lock-free surface holds. They move no version, so they are the one part
    /// of the room the journal position does not describe; a restart reads the same count back
    /// from the log.
    pub texts: usize,
    /// The journal's position and retained size.
    pub journal: JournalHealth,
    /// The log behind it.
    pub store: StoreHealth,
    /// The counters.
    pub counters: Counters,
}

impl Health {
    /// One room's view for a listener's aggregate answer: the same JSON without the fields that
    /// describe the listener (`version`, `contract`, `rooms`), which the aggregate prints once.
    pub fn room_view(&self) -> Value {
        let mut value = self.json();
        if let Some(map) = value.as_object_mut() {
            map.remove("version");
            map.remove("contract");
            map.remove("rooms");
        }
        value
    }

    /// `degraded` when the log stopped taking writes, `ok` otherwise. A memory room is `ok`: it
    /// never promised durability.
    pub fn status(&self) -> Status {
        match self.store.state {
            StoreState::Broken => Status::Degraded,
            StoreState::Memory | StoreState::Ok => Status::Ok,
        }
    }

    /// The JSON `/healthz` answers. Field names are part of the host's surface.
    pub fn json(&self) -> Value {
        let mut store = json!({
            "state": self.store.state.as_str(),
            "last_durable_version": self.store.last_durable_version,
            "bytes": self.store.bytes,
            "torn_tail_bytes": self.store.torn_tail_bytes,
        });
        if let Some(reason) = &self.store.reason {
            store["reason"] = json!(reason);
        }
        json!({
            "status": self.status().as_str(),
            "version": self.version,
            "contract": self.contract,
            "rooms": self.rooms,
            "clients": self.clients,
            "texts": self.texts,
            "journal": {
                "head": self.journal.head,
                "base": self.journal.base,
                "entries": self.journal.entries,
                "bytes": self.journal.bytes,
            },
            "store": store,
            "metrics": {
                "appends": self.counters.appends,
                "completions": self.counters.completions,
                "snapshots": self.counters.snapshots,
                "compactions": self.counters.compactions,
                "refusals": self.counters.refusals,
            },
        })
    }

    /// The Prometheus text `/metrics` answers. Every value is a gauge or a monotonic counter, so a
    /// scrape can alert on a broken store (`gridcraft_relay_store_ok 0`) or a stalled room
    /// (`gridcraft_relay_durable_version` not moving) without parsing the JSON.
    pub fn metrics(&self) -> String {
        let up = match self.status() {
            Status::Ok => 1,
            Status::Degraded => 0,
        };
        let store_ok = match self.store.state {
            StoreState::Broken => 0,
            StoreState::Memory | StoreState::Ok => 1,
        };
        let mut out = String::new();
        let _ = writeln!(out, "# HELP gridcraft_relay_up Whether the room takes new writes (1) or refuses until a restart (0).");
        let _ = writeln!(out, "# TYPE gridcraft_relay_up gauge");
        let _ = writeln!(out, "gridcraft_relay_up {up}");
        let _ = writeln!(out, "# TYPE gridcraft_relay_version_info gauge");
        let _ = writeln!(out, "gridcraft_relay_version_info{{version=\"{}\",contract=\"{}\"}} 1", self.version, self.contract);
        let _ = writeln!(out, "# TYPE gridcraft_relay_rooms gauge");
        let _ = writeln!(out, "gridcraft_relay_rooms {}", self.rooms);
        let _ = writeln!(out, "# TYPE gridcraft_relay_clients gauge");
        let _ = writeln!(out, "gridcraft_relay_clients {}", self.clients);
        let _ = writeln!(out, "# TYPE gridcraft_relay_texts gauge");
        let _ = writeln!(out, "gridcraft_relay_texts {}", self.texts);
        let _ = writeln!(out, "# TYPE gridcraft_relay_head_version gauge");
        let _ = writeln!(out, "gridcraft_relay_head_version {}", self.journal.head);
        let _ = writeln!(out, "# TYPE gridcraft_relay_base_version gauge");
        let _ = writeln!(out, "gridcraft_relay_base_version {}", self.journal.base);
        let _ = writeln!(out, "# TYPE gridcraft_relay_journal_entries gauge");
        let _ = writeln!(out, "gridcraft_relay_journal_entries {}", self.journal.entries);
        let _ = writeln!(out, "# TYPE gridcraft_relay_journal_bytes gauge");
        let _ = writeln!(out, "gridcraft_relay_journal_bytes {}", self.journal.bytes);
        let _ = writeln!(out, "# TYPE gridcraft_relay_durable_version gauge");
        let _ = writeln!(out, "gridcraft_relay_durable_version {}", self.store.last_durable_version);
        let _ = writeln!(out, "# TYPE gridcraft_relay_store_bytes gauge");
        let _ = writeln!(out, "gridcraft_relay_store_bytes {}", self.store.bytes);
        let _ = writeln!(out, "# TYPE gridcraft_relay_store_ok gauge");
        let _ = writeln!(out, "gridcraft_relay_store_ok {store_ok}");
        let _ = writeln!(out, "# TYPE gridcraft_relay_torn_tail_bytes gauge");
        let _ = writeln!(out, "gridcraft_relay_torn_tail_bytes {}", self.store.torn_tail_bytes);
        let _ = writeln!(out, "# TYPE gridcraft_relay_appends_total counter");
        let _ = writeln!(out, "gridcraft_relay_appends_total {}", self.counters.appends);
        let _ = writeln!(out, "# TYPE gridcraft_relay_completions_total counter");
        let _ = writeln!(out, "gridcraft_relay_completions_total {}", self.counters.completions);
        let _ = writeln!(out, "# TYPE gridcraft_relay_snapshots_total counter");
        let _ = writeln!(out, "gridcraft_relay_snapshots_total {}", self.counters.snapshots);
        let _ = writeln!(out, "# TYPE gridcraft_relay_compactions_total counter");
        let _ = writeln!(out, "gridcraft_relay_compactions_total {}", self.counters.compactions);
        let _ = writeln!(out, "# TYPE gridcraft_relay_refusals_total counter");
        let _ = writeln!(out, "gridcraft_relay_refusals_total {}", self.counters.refusals);
        out
    }
}

/// One HTTP answer, head and body apart so a test can read the body without the socket.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Reply {
    /// The HTTP status code.
    pub status: u16,
    /// The `Content-Type` the body is written with.
    pub content_type: &'static str,
    /// The body, `Content-Length` derived from it.
    pub body: String,
}

/// Whether a request target is one of the two routes this module serves. The transport asks before
/// it reads the room's health, so a WebSocket upgrade never pays for a health snapshot.
pub fn serves(target: &str) -> bool {
    matches!(target.split('?').next().unwrap_or(target), "/healthz" | "/metrics")
}

/// The per-room form of a health route: `(/healthz, id)` or `(/metrics, id)`.
fn room_route(target: &str) -> Option<(&'static str, String)> {
    let path = target.split('?').next().unwrap_or(target);
    for (prefix, route) in [("/healthz/", "/healthz"), ("/metrics/", "/metrics")] {
        if let Some(id) = path.strip_prefix(prefix)
            && !id.is_empty()
            && !id.contains('/')
        {
            return Some((route, id.to_owned()));
        }
    }
    None
}

/// Whether the transport should answer this target before any upgrade: the aggregate routes or a
/// room's own.
pub fn serves_any(target: &str) -> bool {
    serves(target) || room_route(target).is_some()
}

/// Answer a health or metrics `GET` for one room or for the whole registry. With one room the
/// answer is exactly [`answer`]'s, so a single-room host reads the body it always did; with
/// several, `/healthz` names each room under `room` and `/metrics` labels every gauge with it.
/// `/healthz/<id>` and `/metrics/<id>` answer that one room, and an unknown room is a 404.
pub fn answer_rooms(rooms: &[(String, Health)], method: &str, target: &str) -> Option<Reply> {
    if let Some((route, id)) = room_route(target) {
        if method != "GET" {
            return Some(method_only());
        }
        let Some((_, health)) = rooms.iter().find(|(room, _)| room == &id) else {
            return Some(Reply { status: 404, content_type: "text/plain; charset=utf-8", body: format!("no room `{id}` on this listener\n") });
        };
        return answer(health, method, route);
    }
    if !serves(target) {
        return None;
    }
    if method != "GET" {
        return Some(method_only());
    }
    if rooms.len() == 1 {
        return answer(&rooms[0].1, method, target);
    }
    let path = target.split('?').next().unwrap_or(target);
    Some(match path {
        "/healthz" => {
            let degraded = rooms.iter().any(|(_, health)| health.status() == Status::Degraded);
            let status = if degraded { 503 } else { 200 };
            Reply { status, content_type: "application/json", body: aggregate_json(rooms).to_string() }
        }
        _ => Reply { status: 200, content_type: "text/plain; version=0.0.4; charset=utf-8", body: aggregate_metrics(rooms) },
    })
}

fn method_only() -> Reply {
    Reply { status: 405, content_type: "text/plain; charset=utf-8", body: "the health surface answers GET only\n".to_owned() }
}

/// The JSON `/healthz` answers for a multi-room listener: the totals once, then each room's view.
fn aggregate_json(rooms: &[(String, Health)]) -> Value {
    let degraded = rooms.iter().any(|(_, health)| health.status() == Status::Degraded);
    let clients: usize = rooms.iter().map(|(_, health)| health.clients).sum();
    let texts: usize = rooms.iter().map(|(_, health)| health.texts).sum();
    let mut each = serde_json::Map::new();
    for (id, health) in rooms {
        each.insert(id.clone(), health.room_view());
    }
    json!({
        "status": if degraded { "degraded" } else { "ok" },
        "version": VERSION,
        "contract": CONTRACT_VERSION,
        "rooms": rooms.len(),
        "clients": clients,
        "texts": texts,
        "room": Value::Object(each),
    })
}

/// The Prometheus text `/metrics` answers for several rooms: the totals once, then each room's
/// gauges and counters under a `room` label.
fn aggregate_metrics(rooms: &[(String, Health)]) -> String {
    let up = if rooms.iter().any(|(_, health)| health.status() == Status::Degraded) { 0 } else { 1 };
    let clients: usize = rooms.iter().map(|(_, health)| health.clients).sum();
    let texts: usize = rooms.iter().map(|(_, health)| health.texts).sum();
    let mut out = String::new();
    let _ = writeln!(out, "# TYPE gridcraft_relay_up gauge");
    let _ = writeln!(out, "gridcraft_relay_up {up}");
    let _ = writeln!(out, "gridcraft_relay_version_info{{version=\"{VERSION}\",contract=\"{CONTRACT_VERSION}\"}} 1");
    let _ = writeln!(out, "# TYPE gridcraft_relay_rooms gauge");
    let _ = writeln!(out, "gridcraft_relay_rooms {}", rooms.len());
    let _ = writeln!(out, "gridcraft_relay_clients {clients}");
    let _ = writeln!(out, "gridcraft_relay_texts {texts}");
    for (id, health) in rooms {
        let room = label(id);
        let room_up = if health.status() == Status::Degraded { 0 } else { 1 };
        let store_ok = if health.store.state == StoreState::Broken { 0 } else { 1 };
        let _ = writeln!(out, "gridcraft_relay_room_up{{room=\"{room}\"}} {room_up}");
        let _ = writeln!(out, "gridcraft_relay_room_clients{{room=\"{room}\"}} {}", health.clients);
        let _ = writeln!(out, "gridcraft_relay_room_texts{{room=\"{room}\"}} {}", health.texts);
        let _ = writeln!(out, "gridcraft_relay_room_head_version{{room=\"{room}\"}} {}", health.journal.head);
        let _ = writeln!(out, "gridcraft_relay_room_durable_version{{room=\"{room}\"}} {}", health.store.last_durable_version);
        let _ = writeln!(out, "gridcraft_relay_room_store_ok{{room=\"{room}\"}} {store_ok}");
        let _ = writeln!(out, "gridcraft_relay_room_refusals_total{{room=\"{room}\"}} {}", health.counters.refusals);
    }
    out
}

/// Escape one label value so a document that carries a quote or a backslash cannot break the
/// scrape's syntax.
fn label(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            other => out.push(other),
        }
    }
    out
}

/// Answer a health or metrics `GET`; `None` when the target is not one of the two routes, so the
/// caller falls through to the WebSocket upgrade.
pub fn answer(health: &Health, method: &str, target: &str) -> Option<Reply> {
    let path = target.split('?').next().unwrap_or(target);
    if !serves(target) {
        return None;
    }
    if method != "GET" {
        return Some(Reply { status: 405, content_type: "text/plain; charset=utf-8", body: "the health surface answers GET only\n".to_owned() });
    }
    Some(match path {
        // A broken log is a 503: a probe and a load balancer both read the status line, so the
        // room leaves the rotation instead of accepting sets it cannot store.
        "/healthz" => {
            let status = match health.status() {
                Status::Ok => 200,
                Status::Degraded => 503,
            };
            Reply { status, content_type: "application/json", body: health.json().to_string() }
        }
        _ => Reply { status: 200, content_type: "text/plain; version=0.0.4; charset=utf-8", body: health.metrics() },
    })
}

/// The full HTTP/1.1 response bytes for a reply, including the head a plain socket needs.
pub fn render(reply: &Reply) -> String {
    let reason = match reply.status {
        200 => "OK",
        404 => "Not Found",
        405 => "Method Not Allowed",
        503 => "Service Unavailable",
        _ => "Unknown",
    };
    format!(
        "HTTP/1.1 {} {reason}\r\nContent-Type: {}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n{}",
        reply.status,
        reply.content_type,
        reply.body.len(),
        reply.body
    )
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    fn sample(state: StoreState) -> Health {
        Health {
            version: VERSION,
            contract: CONTRACT_VERSION,
            rooms: 1,
            clients: 3,
            texts: 2,
            journal: JournalHealth { head: 9, base: 7, entries: 2, bytes: 640 },
            store: StoreHealth {
                state,
                last_durable_version: 9,
                bytes: 2_048,
                torn_tail_bytes: 12,
                reason: matches!(state, StoreState::Broken).then(|| "the disk is full".to_owned()),
            },
            counters: Counters { appends: 9, completions: 9, snapshots: 1, compactions: 2, refusals: 4 },
        }
    }

    #[test]
    fn a_healthy_room_answers_json_with_its_journal_and_store() {
        let reply = answer(&sample(StoreState::Ok), "GET", "/healthz?probe=1").expect("a health probe");
        assert_eq!(reply.status, 200);
        assert_eq!(reply.content_type, "application/json");
        let body: serde_json::Value = serde_json::from_str(&reply.body).expect("the body is JSON");
        assert_eq!(body["status"], "ok");
        assert_eq!(body["version"], VERSION);
        assert_eq!(body["contract"], "1");
        assert_eq!(body["rooms"], 1);
        assert_eq!(body["clients"], 3);
        assert_eq!(body["texts"], 2);
        assert_eq!(body["journal"]["head"], 9);
        assert_eq!(body["journal"]["base"], 7);
        assert_eq!(body["journal"]["entries"], 2);
        assert_eq!(body["journal"]["bytes"], 640);
        assert_eq!(body["store"]["state"], "ok");
        assert_eq!(body["store"]["last_durable_version"], 9);
        assert_eq!(body["store"]["torn_tail_bytes"], 12);
        assert!(body["store"].get("reason").is_none(), "a standing log has no reason");
        assert_eq!(body["metrics"]["appends"], 9);
        assert_eq!(body["metrics"]["refusals"], 4);
    }

    #[test]
    fn a_broken_store_is_degraded_with_a_reason_and_a_503() {
        let health = sample(StoreState::Broken);
        assert_eq!(health.status(), Status::Degraded);
        let reply = answer(&health, "GET", "/healthz").expect("a health probe");
        assert_eq!(reply.status, 503);
        let body: serde_json::Value = serde_json::from_str(&reply.body).expect("the body is JSON");
        assert_eq!(body["status"], "degraded");
        assert_eq!(body["store"]["state"], "broken");
        assert_eq!(body["store"]["reason"], "the disk is full");
        assert_eq!(body["store"]["last_durable_version"], 9, "the last durable version is still reported");
    }

    #[test]
    fn the_metrics_render_every_counter() {
        let text = answer(&sample(StoreState::Ok), "GET", "/metrics").expect("a metrics probe");
        assert_eq!(text.status, 200);
        assert!(text.content_type.starts_with("text/plain"));
        for line in [
            "gridcraft_relay_up 1",
            "gridcraft_relay_rooms 1",
            "gridcraft_relay_clients 3",
            "gridcraft_relay_texts 2",
            "gridcraft_relay_head_version 9",
            "gridcraft_relay_base_version 7",
            "gridcraft_relay_journal_entries 2",
            "gridcraft_relay_journal_bytes 640",
            "gridcraft_relay_durable_version 9",
            "gridcraft_relay_store_bytes 2048",
            "gridcraft_relay_store_ok 1",
            "gridcraft_relay_torn_tail_bytes 12",
            "gridcraft_relay_appends_total 9",
            "gridcraft_relay_completions_total 9",
            "gridcraft_relay_snapshots_total 1",
            "gridcraft_relay_compactions_total 2",
            "gridcraft_relay_refusals_total 4",
        ] {
            assert!(text.body.lines().any(|candidate| candidate == line), "the scrape carries `{line}`:\n{}", text.body);
        }
        assert!(text.body.contains(&format!("version=\"{VERSION}\"")), "the scrape names the build");
        let broken = answer(&sample(StoreState::Broken), "GET", "/metrics").expect("a metrics probe");
        assert!(broken.body.contains("gridcraft_relay_store_ok 0"), "a broken log shows up in the scrape");
        assert!(broken.body.contains("gridcraft_relay_up 0"), "a broken room is not up");
    }

    #[test]
    fn a_room_without_a_log_is_healthy_and_says_so() {
        let mut health = sample(StoreState::Memory);
        health.store.bytes = 0;
        health.store.last_durable_version = 0;
        health.store.reason = None;
        assert_eq!(health.status(), Status::Ok, "a memory room never promised durability");
        let reply = answer(&health, "GET", "/healthz").expect("a health probe");
        assert_eq!(reply.status, 200);
        let body: serde_json::Value = serde_json::from_str(&reply.body).expect("the body is JSON");
        assert_eq!(body["store"]["state"], "memory");
        assert_eq!(body["store"]["last_durable_version"], 0);
    }

    #[test]
    fn the_routes_are_exactly_the_two_and_get_only() {
        assert!(answer(&sample(StoreState::Ok), "GET", "/").is_none(), "the root is the WebSocket upgrade");
        assert!(answer(&sample(StoreState::Ok), "GET", "/health").is_none(), "the route is `/healthz`");
        let refused = answer(&sample(StoreState::Ok), "POST", "/healthz").expect("the route exists");
        assert_eq!(refused.status, 405);
    }

    #[test]
    fn a_rendered_reply_is_a_plain_http_response() {
        let reply = answer(&sample(StoreState::Ok), "GET", "/healthz").expect("a health probe");
        let head = render(&reply);
        assert!(head.starts_with("HTTP/1.1 200 OK\r\n"), "{head}");
        assert!(head.contains(&format!("Content-Length: {}\r\n", reply.body.len())), "{head}");
        assert!(head.contains("Connection: close"));
    }
}
