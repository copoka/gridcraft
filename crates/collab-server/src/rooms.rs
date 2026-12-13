//! Several documents under one listener.
//!
//! [`LiveRelay`](crate::LiveRelay) is authoritative for one room, so a host that holds more than one
//! document needs a registry between the socket and the relays. [`Rooms`] keys a relay by the
//! document it serves; the address and port are shared and the room is chosen when a connection
//! joins. Each room keeps its own journal, snapshot, health and roles, and removing one leaves its
//! neighbours serving.
//!
//! The registry also counts the sockets bound to each room, because an idle room is a host's
//! concern and a socket's end is the server's event, not the relay's: a session outlives its socket
//! (a reconnect resumes it), so the admitted sessions cannot say whether anyone is still reading.
//! [`Rooms::reap`] unloads a room that no socket has held for the TTL, and only such a room: a room
//! with a connection keeps serving. Unloading drops the relay handle, not the data — a durable room
//! keeps its log on disk, and the host re-inserts it (or leaves it to a lazy open) when a client
//! comes back. The host opts into the sweep with [`Rooms::with_idle_ttl`]; without it a sweep with
//! an explicit TTL is still available to an embedder that owns its own clock.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard};

use crate::health::Health;
use crate::relay::LiveRelay;

/// What the registry knows about one room's sockets: how many connections are bound to it, and when
/// it was last observed empty. `None` means the idle clock has not started — a fresh room, or one
/// that just took a connection — so the room gets a full TTL from the first sweep that sees it
/// empty rather than from when it was opened.
#[derive(Clone, Copy, Default)]
struct Activity {
    connections: usize,
    idle_since_ms: Option<u64>,
}

/// The rooms and their socket counts under one lock, so a connection cannot be counted after a
/// sweep decided the room was empty and before it is unloaded.
#[derive(Default)]
struct Registry {
    rooms: BTreeMap<String, Arc<LiveRelay>>,
    activity: BTreeMap<String, Activity>,
}

/// The rooms one listener serves, keyed by the document each is authoritative for.
#[derive(Clone, Default)]
pub struct Rooms {
    rooms: Arc<Mutex<Registry>>,
    idle_ttl_ms: Option<u64>,
}

impl Rooms {
    /// An empty registry that never unloads an idle room on its own.
    pub fn new() -> Rooms {
        Rooms::default()
    }

    /// The registry with one room added; a builder for a host that opens its rooms up front.
    pub fn with(self, document: impl Into<String>, relay: Arc<LiveRelay>) -> Rooms {
        self.insert(document, relay);
        self
    }

    /// The registry whose listener unloads a room that no connection has held for `ttl_ms`. Zero
    /// turns the sweep off. The clock is the listener's; an embedder that runs its own sweep
    /// passes its own `now_ms` to [`Rooms::reap`].
    pub fn with_idle_ttl(mut self, ttl_ms: u64) -> Rooms {
        self.idle_ttl_ms = (ttl_ms > 0).then_some(ttl_ms);
        self
    }

    /// The TTL the listener sweeps with, if it sweeps at all.
    pub fn idle_ttl(&self) -> Option<u64> {
        self.idle_ttl_ms
    }

    /// Add a room, keyed by the document it serves. A second relay for the same document replaces
    /// the first, so a host restarts a room by inserting its new relay; the new room starts with a
    /// full idle TTL and a connection count of zero.
    pub fn insert(&self, document: impl Into<String>, relay: Arc<LiveRelay>) {
        let document = document.into();
        let mut registry = self.lock();
        registry.rooms.insert(document.clone(), relay);
        registry.activity.insert(document, Activity::default());
    }

    /// Stop serving a room. A connection already bound to it keeps its own handle, so every new
    /// connection and probe sees it gone while the client mid-session still reads its room.
    pub fn remove(&self, document: &str) -> Option<Arc<LiveRelay>> {
        let mut registry = self.lock();
        registry.activity.remove(document);
        registry.rooms.remove(document)
    }

    /// The relay for `document`, if this listener serves it.
    pub fn get(&self, document: &str) -> Option<Arc<LiveRelay>> {
        self.lock().rooms.get(document).cloned()
    }

    /// Count one connection as bound to `document`. The server calls this when a connection picks
    /// its room, and the room cannot be unloaded while the count is above zero.
    pub fn attach(&self, document: &str) {
        let mut registry = self.lock();
        if !registry.rooms.contains_key(document) {
            return;
        }
        let activity = registry.activity.entry(document.to_owned()).or_default();
        activity.connections = activity.connections.saturating_add(1);
        activity.idle_since_ms = None;
    }

    /// Count one connection out. When the last one leaves, the idle clock starts at `now_ms`, so a
    /// room is measured from the moment it became empty rather than from the sweep that noticed it.
    pub fn detach(&self, document: &str, now_ms: u64) {
        let mut registry = self.lock();
        let Some(activity) = registry.activity.get_mut(document) else { return };
        activity.connections = activity.connections.saturating_sub(1);
        if activity.connections == 0 {
            activity.idle_since_ms = Some(now_ms);
        }
    }

    /// How many connections are bound to `document`. A room that is not served counts as zero.
    pub fn active(&self, document: &str) -> usize {
        self.lock().activity.get(document).map_or(0, |activity| activity.connections)
    }

    /// Unload every room that no connection has held for at least `ttl_ms` as of `now_ms`, and
    /// return the documents it took out. A room with a connection is untouched whatever its age; a
    /// room seen empty for the first time only starts its clock, so it gets a full TTL. Unloading
    /// drops the registry's handle, never the room's data: a durable room's log stays on disk.
    pub fn reap(&self, now_ms: u64, ttl_ms: u64) -> Vec<String> {
        if ttl_ms == 0 {
            return Vec::new();
        }
        let mut registry = self.lock();
        let mut reaped = Vec::new();
        for (document, activity) in &mut registry.activity {
            if activity.connections > 0 {
                continue;
            }
            let since = *activity.idle_since_ms.get_or_insert(now_ms);
            if now_ms.saturating_sub(since) >= ttl_ms {
                reaped.push(document.clone());
            }
        }
        for document in &reaped {
            registry.activity.remove(document);
            registry.rooms.remove(document);
        }
        reaped
    }

    /// How many rooms the listener serves.
    pub fn len(&self) -> usize {
        self.lock().rooms.len()
    }

    /// Whether the listener serves no room at all.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The documents the listener serves, in order.
    pub fn ids(&self) -> Vec<String> {
        self.lock().rooms.keys().cloned().collect()
    }

    /// Every room's health, in document order. The registry lock is released before a relay is
    /// asked, so a slow room cannot hold the registry while it answers.
    pub fn health(&self) -> Vec<(String, Health)> {
        let rooms: Vec<(String, Arc<LiveRelay>)> = self.lock().rooms.iter().map(|(document, relay)| (document.clone(), relay.clone())).collect();
        rooms.into_iter().map(|(document, relay)| (document, relay.health())).collect()
    }

    fn lock(&self) -> MutexGuard<'_, Registry> {
        self.rooms.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

/// The room a request target names, if any. Two spellings are accepted, `/room/<id>` and `/<id>`;
/// the health routes are not rooms. A target with no segment (`/`, `/room/`) names no room, so the
/// connection selects one from its first frame instead.
pub fn room_of(target: &str) -> Option<String> {
    let path = target.split('?').next().unwrap_or(target);
    let rest = path.strip_prefix('/')?;
    let mut segments = rest.split('/').filter(|segment| !segment.is_empty());
    let first = segments.next()?;
    if matches!(first, "healthz" | "metrics") {
        return None;
    }
    let id = if first == "room" { segments.next()? } else { first };
    // A deeper path is not a room selector; it is refused rather than truncated.
    if segments.next().is_some() {
        return None;
    }
    Some(id.to_owned())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use craft_live::DocumentId;

    fn rooms(documents: &[&str]) -> Rooms {
        let rooms = Rooms::new();
        for document in documents {
            rooms.insert(*document, Arc::new(LiveRelay::new(DocumentId::new(*document), 8)));
        }
        rooms
    }

    #[test]
    fn a_path_names_one_room_or_none() {
        assert_eq!(room_of("/room/book-a").as_deref(), Some("book-a"));
        assert_eq!(room_of("/book-b").as_deref(), Some("book-b"));
        assert_eq!(room_of("/book-b?token=abc").as_deref(), Some("book-b"));
        assert_eq!(room_of("/room/book-a/").as_deref(), Some("book-a"), "a trailing slash is the same room");
        assert_eq!(room_of("/room/book-a/extra"), None, "a deeper path is not a selector");
        assert_eq!(room_of("/"), None);
        assert_eq!(room_of("/room/"), None);
        assert_eq!(room_of("/healthz"), None);
        assert_eq!(room_of("/healthz/book-a"), None);
        assert_eq!(room_of("/metrics"), None);
    }

    #[test]
    fn a_registry_keys_rooms_by_document_and_reports_their_health() {
        let rooms = Rooms::new()
            .with("book-a", Arc::new(LiveRelay::new(DocumentId::new("book-a"), 8)))
            .with("book-b", Arc::new(LiveRelay::new(DocumentId::new("book-b"), 8)));
        assert_eq!(rooms.len(), 2);
        assert_eq!(rooms.ids(), vec!["book-a".to_owned(), "book-b".to_owned()]);
        assert_eq!(rooms.health().len(), 2);
        assert!(rooms.get("book-a").is_some());
        assert!(rooms.get("book-c").is_none());
        assert!(rooms.remove("book-a").is_some());
        assert_eq!(rooms.len(), 1, "removing a room leaves its neighbour");
    }

    #[test]
    fn only_an_empty_room_ages_out() {
        let rooms = rooms(&["book-a", "book-b"]);
        rooms.attach("book-a");
        assert!(rooms.reap(5_000, 1_000).is_empty(), "a room seen empty for the first time only starts its clock");
        assert_eq!(rooms.reap(6_000, 1_000), vec!["book-b".to_owned()], "the room no connection holds is unloaded");
        assert_eq!(rooms.active("book-a"), 1);
        assert!(rooms.get("book-a").is_some(), "a held room never ages out");
        assert!(rooms.get("book-b").is_none());
        assert_eq!(rooms.len(), 1);
    }

    #[test]
    fn a_disconnect_starts_the_clock_and_a_reconnect_stops_it() {
        let rooms = rooms(&["book-a"]);
        rooms.attach("book-a");
        rooms.detach("book-a", 10);
        assert_eq!(rooms.active("book-a"), 0);
        assert!(rooms.reap(1_009, 1_000).is_empty(), "the clock started at the disconnect, not at the sweep");
        rooms.attach("book-a");
        assert!(rooms.reap(9_999, 1_000).is_empty(), "a room that took a connection is not unloaded");
        rooms.detach("book-a", 20_000);
        assert_eq!(rooms.reap(21_000, 1_000), vec!["book-a".to_owned()]);
        assert!(rooms.is_empty());
    }

    #[test]
    fn a_registry_without_a_ttl_never_sweeps() {
        let rooms = rooms(&["book-a"]);
        assert_eq!(rooms.idle_ttl(), None);
        assert!(rooms.reap(u64::MAX, 0).is_empty(), "a zero TTL is no sweep");
        assert_eq!(Rooms::new().with_idle_ttl(30_000).idle_ttl(), Some(30_000));
        assert_eq!(Rooms::new().with_idle_ttl(0).idle_ttl(), None, "zero turns the sweep off");
    }
}
