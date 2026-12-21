//! The authoritative half of a GridCraft live room and its WebSocket/JWT transport.
//!
//! [`LiveRelay`] is RFC-0020 (`craft-live`) over one authoritative
//! [`Replica`](gridcraft_collab_adapter::Replica): a join receives the ordered tail as
//! `Body::Frame` entries, a command is sequenced with the relay's role, and presence is opaque.
//! One-time-key invites live on the same state: `mint` issues a key, `arrive` previews it without
//! consuming, `open` redeems it exactly once with an idempotent same-redeemer retry, and a grant
//! outlives its key (RFC-0020 invite guarantees). The journal compacts from the front: an evicted
//! set advances a base replica, so a client that resumes below the compaction point receives a
//! [`Snapshot`](gridcraft_collab_adapter::Snapshot) frame first and the remaining tail after it.
//! [`Server`] is the RFC 6455 host behind HS256 JWT; [`RemoteSession`] is the client half. Signing
//! and issuance stay with the cabinet, [`sign`] exists for hosts and tests. A host that holds more
//! than one document serves them from one listener through [`Rooms`]: the address and port are
//! shared, the room is chosen when a connection joins (a path segment, the token's document, or the
//! session its first frame resumes), and each room keeps its own journal, snapshot, health and
//! roles. The host's operating surface is [`health`]: `/healthz` and `/metrics` answer a plain GET
//! for the whole listener or one room (`/healthz/<id>`), before any upgrade and behind no token.

#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::unimplemented, clippy::todo, clippy::unreachable)]
#![forbid(unsafe_code)]

pub mod auth;
mod changes;
mod client;
pub mod health;
pub mod protocol;
mod relay;
mod rooms;
mod server;
mod snapshot;
mod store;
mod wire;

pub use auth::{APP, AuthError, Claims, sign, verify};
pub use client::{ClientError, RemoteSession};
pub use health::{Counters, Health, JournalHealth, Status, StoreHealth, StoreState};
pub use relay::LiveRelay;
pub use rooms::Rooms;
pub use server::Server;
pub use store::StoreError;

use craft_live::{Body, Entry, Frame, Scope};

/// Re-wrap a relay's `Body::Frame` tail in the adapter's command envelope. The frame bytes are the
/// same JSON `ChangeSet` a client submits; a command entry passes through unchanged.
pub fn command_tail(tail: &[Entry]) -> Vec<Entry> {
    tail.iter()
        .map(|entry| match &entry.body {
            Body::Frame(frame) => Entry {
                sequence: entry.sequence,
                body: Body::Command { scope: Scope::new(gridcraft_collab_adapter::CHANGE_SCOPE), payload: frame.bytes().to_vec() },
            },
            _ => entry.clone(),
        })
        .collect()
}

/// Assemble the part replies a join or tail streams ahead of its final answer into the entries
/// they name (a snapshot run becomes one inline snapshot entry, a change-set run one entry at its
/// own version). The browser room reads the same wire as [`RemoteSession`] and needs the same
/// assembly; an incomplete, repeated or mixed run is refused rather than applied truncated.
pub fn assemble_parts(parts: Vec<protocol::Reply>) -> Result<Vec<Entry>, String> {
    client::assemble(parts).map_err(|error| error.to_string())
}

/// The frame a committed change set travels as in a relay tail.
pub(crate) fn frame_of(change: &gridcraft_collab_adapter::ChangeSet) -> Option<Frame> {
    serde_json::to_vec(change).ok().map(Frame::new)
}
