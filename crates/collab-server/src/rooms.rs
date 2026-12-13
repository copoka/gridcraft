//! Several documents under one listener.
//!
//! [`LiveRelay`](crate::LiveRelay) is authoritative for one room, so a host that holds more than one
//! document needs a registry between the socket and the relays. [`Rooms`] keys a relay by the
//! document it serves; the address and port are shared and the room is chosen when a connection
//! joins. Each room keeps its own journal, snapshot, health and roles, and removing one leaves its
//! neighbours serving.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard};

use crate::health::Health;
use crate::relay::LiveRelay;

/// The rooms one listener serves, keyed by the document each is authoritative for.
#[derive(Clone, Default)]
pub struct Rooms {
    rooms: Arc<Mutex<BTreeMap<String, Arc<LiveRelay>>>>,
}

impl Rooms {
    /// An empty registry.
    pub fn new() -> Rooms {
        Rooms::default()
    }

    /// The registry with one room added; a builder for a host that opens its rooms up front.
    pub fn with(self, document: impl Into<String>, relay: Arc<LiveRelay>) -> Rooms {
        self.insert(document, relay);
        self
    }

    /// Add a room, keyed by the document it serves. A second relay for the same document replaces
    /// the first, so a host restarts a room by inserting its new relay.
    pub fn insert(&self, document: impl Into<String>, relay: Arc<LiveRelay>) {
        self.lock().insert(document.into(), relay);
    }

    /// Stop serving a room. A connection already bound to it keeps its own handle, so every new
    /// connection and probe sees it gone while the client mid-session still reads its room.
    pub fn remove(&self, document: &str) -> Option<Arc<LiveRelay>> {
        self.lock().remove(document)
    }

    /// The relay for `document`, if this listener serves it.
    pub fn get(&self, document: &str) -> Option<Arc<LiveRelay>> {
        self.lock().get(document).cloned()
    }

    /// How many rooms the listener serves.
    pub fn len(&self) -> usize {
        self.lock().len()
    }

    /// Whether the listener serves no room at all.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The documents the listener serves, in order.
    pub fn ids(&self) -> Vec<String> {
        self.lock().keys().cloned().collect()
    }

    /// Every room's health, in document order. The registry lock is released before a relay is
    /// asked, so a slow room cannot hold the registry while it answers.
    pub fn health(&self) -> Vec<(String, Health)> {
        let rooms: Vec<(String, Arc<LiveRelay>)> = self.lock().iter().map(|(document, relay)| (document.clone(), relay.clone())).collect();
        rooms.into_iter().map(|(document, relay)| (document, relay.health())).collect()
    }

    fn lock(&self) -> MutexGuard<'_, BTreeMap<String, Arc<LiveRelay>>> {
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
}
