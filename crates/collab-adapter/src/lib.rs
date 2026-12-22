//! GridCraft live-collaboration adapter: the app side of the RFC-0020 contracts.
//!
//! The transport and the authoritative session live elsewhere; this crate owns the document
//! seam. A [`ChangeSet`] is the unit of collaboration, ordered by a monotonically increasing
//! version: [`Replica::author`] writes one, [`Replica::apply_remote`] applies another replica's
//! set, and both run through the same `Document::apply_ops` path, so the result does not depend
//! on who applied it. Sheets are addressed by a session-stable [`SheetKey`], not by name or
//! index, and a rename therefore cannot retarget a concurrent edit.
//!
//! The adapter: cell writes, merges and unmerges, cell styles, pictures and Python cells, sheet
//! rename/add/delete/move, row/column insertion and deletion, ephemeral presence, the relay's
//! authoritative role check, a `.xlsx` commit and reconnect catch-up, and the structural limits
//! closed or refused by name. A format travels as a [`Style`] value interned by the receiver, not
//! as a workbook-local id, so two replicas need not share a style table.
//! A line edit moves floating objects, PivotTables, table columns, Python `xl("…")` literals and
//! the raw anchors of kept form controls and embedded objects through the same model rule the
//! app's commands use, so the collaborative path and the command path produce one document. What
//! cannot be carried faithfully is refused: a Python rewrite that would not fit a cell raises
//! [`ApplyError::Unsupported`]. A structural image recorded at or after the set that carries it
//! raises [`ApplyError::Stale`].
//!
//! A structural set is undoable through a document image: the engine cannot invert a deleted row
//! cell by cell, so a structural step records the workbook before and after it and restores the
//! image only while the document still holds exactly the state that step produced. An image also
//! carries each sheet's kept drawing *parts* (the VML drawing and the kept `<controls>`/`<oleObjects>`
//! together with the parts and relationships they reach), so a structural undo recreates a drawing a
//! replica never held, not merely moves one it did. Kept file content and a sheet's file id never
//! cross the wire; the receiver keeps its own by [`SheetKey`].
//! Presence never enters the document, and a viewer is refused by [`Room::submit`] even when it
//! bypasses the local gate in [`Replica::author`]. The transport is the `craft-libs` `craft-live`
//! session contract: [`Role`] is the contract's, a [`ChangeSet`] travels as the contract's opaque
//! command [`Body`](craft_live::Body), and presence travels as the contract's opaque
//! `(kind, payload)` pair. The app depends on the contract traits, never on a relay
//! implementation; the revision is the ADR-0016 §3 fork pin recorded in `docs/collab/adapters.md`.
//! In a session the relay assigns each set's version: [`Replica::submit`] sends a versionless
//! [`Proposal`] and applies the returned sequence, and [`Replica::apply_entry`] treats an entry at
//! or below the held version as a replay by that same sequence. A relay that compacted its journal
//! hands a lagging client a [`Snapshot`] (the whole document at the compaction point) ahead of the
//! tail; [`Replica::apply_snapshot`] installs it in one step, so catch-up after compaction loses
//! no change and moves no version.
//! Undo is per user: a session that relays several people through one replica undoes the
//! requesting user's last step and nobody else's.
//!
//! Every change set is applied to a copy of the workbook and committed only if all of its
//! operations succeed, so a rejected set leaves the document untouched. Formula results are
//! recalculated after each commit with [`gridcraft_calc::Calc`]: the dependency graph is kept
//! beside the document, so a content set recalculates the cells it wrote and what reads them, and
//! only a structural set (which moves the formulas themselves) rebuilds and evaluates the whole
//! workbook. A workbook that arrives without a calculation ([`Document::new`]) pays that full pass
//! on its first set, as before.

#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::unimplemented, clippy::todo, clippy::unreachable)]
#![forbid(unsafe_code)]

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::sync::Arc;

use craft_live::{Body, DocumentId, Entry, Scope, Sequence, Session, SessionError, SessionId};
use gridcraft_calc::{Calc, Edit, Key};
use gridcraft_core::parse::parse_input;
use gridcraft_core::{CellRef, DateSystem, MAX_COLS, MAX_ROWS, RangeRef, Value};
use gridcraft_formula::adjust;
use gridcraft_model::{Cell, CellPicture, Formula, PyCode, Sheet, Style, StyleId, Visibility, Workbook};
use gridcraft_xlsx::{KeptDrawingParts, KeptDrawings};
use serde::{Deserialize, Serialize};

mod text;

pub use text::{TextAddress, TextDraft, TextStore, cell_text_id, parse_text_id, range_text_id};

/// The largest merged area this increment will clear. Excel allows bigger areas, but clearing
/// them cell by cell is the expensive part of a merge, and the server contract bounds work.
pub const MERGE_CELL_LIMIT: u64 = 1_000_000;

/// A sheet's identity for the lifetime of a session.
///
/// The workbook model has a runtime `SheetUid`, but two replicas get different ones for the same
/// sheet. The session assigns the key once (the initial sheets are keyed by their position) and
/// every change set carries it, so a rename or a reorder cannot retarget an edit.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct SheetKey(pub u64);

/// What a participant may do, in the shared `craft-live` contract's vocabulary.
///
/// Every Craft app names the same three roles (`View`, `Comment`, `Edit`); GridCraft's former
/// local `Owner` maps to `Edit`, because the adapter never gated an owner-only action locally and
/// the contract keeps owner policy on the relay, where it belongs.
pub use craft_live::Role;

/// Whether the role may submit a change set. The relay checks the same rule, so a client that
/// bypasses its local gate still cannot write.
pub trait RoleWrite {
    fn can_write(self) -> bool;
}

impl RoleWrite for Role {
    fn can_write(self) -> bool {
        matches!(self, Role::Edit)
    }
}

/// One kind of ephemeral presence state. Presence is latest-wins per peer and kind, is never
/// persisted and never enters the document (ADR-0006, RFC-0020).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum PresenceKind {
    /// The sheet the peer is looking at.
    ActiveSheet,
    /// The peer's cell cursor.
    Cursor,
    /// The peer's selected range.
    Selection,
    /// The part of the sheet the peer can see: its top-left cell and its size in cells.
    Viewport,
}

/// The app-level presence payload, bounded by the transport (≤2 KiB, ADR-0006). The variant fixes
/// the [`PresenceKind`], so a peer cannot store a cursor under the selection key.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum PresenceValue {
    Sheet(SheetKey),
    Cursor(CellRef),
    Selection(RangeRef),
    Viewport { top: CellRef, rows: u32, cols: u32 },
}

impl PresenceValue {
    pub fn kind(&self) -> PresenceKind {
        match self {
            PresenceValue::Sheet(_) => PresenceKind::ActiveSheet,
            PresenceValue::Cursor(_) => PresenceKind::Cursor,
            PresenceValue::Selection(_) => PresenceKind::Selection,
            PresenceValue::Viewport { .. } => PresenceKind::Viewport,
        }
    }

    /// The contract's opaque `(kind, payload)` pair for this value. The relay stores the pair per
    /// session and kind and never reads the JSON payload.
    pub fn to_payload(&self) -> Result<(String, Vec<u8>), ContractError> {
        let payload = serde_json::to_vec(self).map_err(|error| ContractError::Presence(error.to_string()))?;
        Ok((presence_kind(self.kind()).to_owned(), payload))
    }

    /// Read a contract pair back. A kind GridCraft does not know, or a payload that was stored
    /// under a different kind, is `None` so a malformed frame cannot cross a kind boundary.
    pub fn from_payload(kind: &str, payload: &[u8]) -> Option<PresenceValue> {
        let value: PresenceValue = serde_json::from_slice(payload).ok()?;
        (presence_kind(value.kind()) == kind).then_some(value)
    }
}

/// The contract's `kind` slot for one presence value.
pub fn presence_kind(kind: PresenceKind) -> &'static str {
    match kind {
        PresenceKind::ActiveSheet => "sheet",
        PresenceKind::Cursor => "cursor",
        PresenceKind::Selection => "selection",
        PresenceKind::Viewport => "viewport",
    }
}

/// Why an adapter payload could not cross the contract boundary.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum ContractError {
    #[error("the contract body does not carry a GridCraft change set: {0}")]
    Body(String),
    #[error("the contract payload does not carry GridCraft presence: {0}")]
    Presence(String),
}

/// The scope a GridCraft change set is submitted under: one ordered command stream per document.
///
/// The relay serialises commands in a scope, so a change set travels under this one while
/// `crdt.*` text operations keep their own lock-free path.
pub const CHANGE_SCOPE: &str = "gridcraft:changeset";

/// How long a submit asks the relay to hold [`CHANGE_SCOPE`]. A session holds it for one round
/// trip only, so a dropped client cannot keep the ordered stream locked.
pub const CHANGE_LOCK_MS: u64 = 30_000;

/// The changed cells a remote set carries before [`History::mark_touched`] indexes it instead of
/// scanning it, per recorded cell. Below it a set is a few edits and the scan is cheaper; at or
/// above it a set can be a mass paste, and the scan is the quadratic cost `adapters.md` §Next 17
/// names.
const TOUCH_INDEX_MIN: usize = 32;

/// Ephemeral presence for every peer in a room, one latest value per peer and kind.
///
/// A joining peer is handed the current table; a leave or a closed socket removes the peer at
/// once, and [`Presence::expire`] drops a peer that has been silent for the TTL. Nothing here is
/// serialised into a [`ChangeSet`] or a [`DocumentImage`], and announcing never changes the
/// document version.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Presence {
    peers: BTreeMap<String, BTreeMap<PresenceKind, PresenceValue>>,
    seen: BTreeMap<String, u64>,
}

impl Presence {
    /// Store the peer's latest value of the value's kind, replacing the previous one.
    pub fn announce(&mut self, peer: &str, value: PresenceValue) {
        self.peers.entry(peer.to_owned()).or_default().insert(value.kind(), value);
    }

    /// Record that the peer sent a frame at `now` (a caller-supplied tick; presence has no clock
    /// of its own so tests stay deterministic).
    pub fn touch(&mut self, peer: &str, now: u64) {
        self.seen.insert(peer.to_owned(), now);
    }

    /// Drop every peer whose last frame is at least `ttl` ticks old.
    pub fn expire(&mut self, now: u64, ttl: u64) {
        let stale: Vec<String> = self.seen.iter().filter(|(_, seen)| now.saturating_sub(**seen) >= ttl).map(|(peer, _)| peer.to_owned()).collect();
        for peer in stale {
            self.leave(&peer);
        }
    }

    /// The peer left or its connection closed: forget it immediately (ADR-0006).
    pub fn leave(&mut self, peer: &str) {
        self.peers.remove(peer);
        self.seen.remove(peer);
    }

    pub fn get(&self, peer: &str, kind: PresenceKind) -> Option<&PresenceValue> {
        self.peers.get(peer).and_then(|kinds| kinds.get(&kind))
    }

    /// Every peer with any presence state, in stable order.
    pub fn peers(&self) -> Vec<&str> {
        self.peers.keys().map(String::as_str).collect()
    }

    /// The state a joining peer receives: what every other peer has, never its own stale entries.
    pub fn snapshot_for(&self, joining: &str) -> Vec<(String, PresenceValue)> {
        self.peers
            .iter()
            .filter(|(peer, _)| peer.as_str() != joining)
            .flat_map(|(peer, kinds)| kinds.values().map(|value| (peer.clone(), value.clone())))
            .collect()
    }
}

/// The authoritative relay seam: session identities and roles, plus the ephemeral presence it
/// fans out.
///
/// RFC-0020 and ADR-0008 put the write check on the relay, not on the client: a role comes from
/// the session (the JWT `sub` and `role`), the author of a change set is assigned here from the
/// session and never taken from the set, and a viewer is refused even if it bypasses
/// [`Replica::author`]. The real relay lives behind the `craft-libs` session trait; this in-process
/// room is the conformance double for the adapter side.
#[derive(Clone, Debug, Default)]
pub struct Room {
    roles: BTreeMap<String, Role>,
    presence: Presence,
}

impl Room {
    pub fn new() -> Room {
        Room::default()
    }

    /// Admit a peer with the role the server read from its token.
    pub fn join(&mut self, actor: impl Into<String>, role: Role) {
        self.roles.insert(actor.into(), role);
    }

    /// Change a peer's role. ADR-0008: a role changes only with a new token, so the caller decides
    /// when the session is re-issued; this room only stores the result.
    pub fn grant(&mut self, actor: impl Into<String>, role: Role) {
        self.join(actor, role);
    }

    /// Revoke all access: writes are refused and the peer's presence disappears.
    pub fn revoke(&mut self, actor: &str) {
        self.roles.remove(actor);
        self.presence.leave(actor);
    }

    pub fn role(&self, actor: &str) -> Option<Role> {
        self.roles.get(actor).copied()
    }

    pub fn presence(&self) -> &Presence {
        &self.presence
    }

    /// Latest-wins presence from any admitted peer, viewers included (ADR-0006).
    pub fn announce(&mut self, actor: &str, value: PresenceValue) -> Result<(), ApplyError> {
        if !self.roles.contains_key(actor) {
            return Err(ApplyError::NotInSession(actor.to_owned()));
        }
        self.presence.announce(actor, value);
        Ok(())
    }

    /// The presence a joining peer is handed; a viewer may ask for it too.
    pub fn snapshot_for(&self, actor: &str) -> Result<Vec<(String, PresenceValue)>, ApplyError> {
        if !self.roles.contains_key(actor) {
            return Err(ApplyError::NotInSession(actor.to_owned()));
        }
        Ok(self.presence.snapshot_for(actor))
    }

    /// Admit a change set as `session`, the identity the relay read from the token.
    ///
    /// The author field is overwritten from the session, a viewer is refused with
    /// [`ApplyError::Forbidden`], and a reserved undo/redo op is refused even from an editor. The
    /// returned set is what the relay broadcasts; the adapter applies it through
    /// [`Replica::apply_remote`].
    pub fn submit(&mut self, session: &str, change: ChangeSet) -> Result<ChangeSet, ApplyError> {
        let Some(role) = self.roles.get(session).copied() else {
            return Err(ApplyError::NotInSession(session.to_owned()));
        };
        if !role.can_write() {
            return Err(ApplyError::Forbidden(session.to_owned()));
        }
        if change.ops.iter().any(is_reserved) {
            return Err(ApplyError::ReservedOp);
        }
        let mut accepted = change;
        // ADR-0008 §7: the author comes from the token, not from the operation body.
        accepted.actor = session.to_owned();
        Ok(accepted)
    }
}

/// Why a change set exists. An undo or redo is itself an ordered change set, so the room applies
/// it like any other.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Origin {
    #[default]
    Edit,
    Undo,
    Redo,
}

/// What a cell write means.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum CellInput {
    /// Text as it would be typed into the formula bar. A leading `=` makes it a formula;
    /// everything else is parsed as a value by [`gridcraft_core::parse::parse_input`].
    Auto(String),
    /// Remove the content, keeping the cell's style (Excel's Delete).
    Blank,
}

/// The two line axes of a sheet. Kept local so the wire form does not depend on a formula crate
/// type that has no serde representation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Axis {
    Rows,
    Cols,
}

impl Axis {
    fn limit(self) -> u32 {
        match self {
            Axis::Rows => MAX_ROWS,
            Axis::Cols => MAX_COLS,
        }
    }

    fn adjust(self) -> adjust::Axis {
        match self {
            Axis::Rows => adjust::Axis::Rows,
            Axis::Cols => adjust::Axis::Cols,
        }
    }
}

/// The workbook and sheet keys at one point of a document's history.
///
/// A structural edit is not invertible cell by cell (a deleted row's content is gone, and an
/// insert rewrites references in other sheets), so undo stores the document image on both sides
/// of the step. Applying an image replaces the workbook wholesale; [`Replica::undo`] accepts that
/// only while the document still equals the step's `after` image, so a peer's later write is never
/// silently overwritten.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DocumentImage {
    pub workbook: Workbook,
    pub keys: Vec<SheetKey>,
    /// The version the image was taken at. A set only ever carries a state from *before* it, so a
    /// receiver refuses an image recorded at or after its own version ([`ApplyError::Stale`]): an
    /// image cannot be the inverse of a document it has not happened to yet.
    #[serde(default)]
    pub version: u64,
    /// Each sheet's kept form controls and embedded objects at image time, keyed by [`SheetKey`]:
    /// their raw anchors and the drawing parts themselves. Carrying the parts lets a structural
    /// undo recreate a drawing a replica never held; carrying the anchors lets a receiver that
    /// already holds the parts move them to the image's positions.
    #[serde(default)]
    pub kept: Vec<SheetKeptDrawings>,
}

/// One sheet's kept drawing content inside a [`DocumentImage`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SheetKeptDrawings {
    pub key: SheetKey,
    #[serde(default)]
    pub drawings: KeptDrawings,
    /// The kept drawing parts (VML, `<controls>`/`<oleObjects>`, and the parts they reach), so a
    /// replica can recreate them at the recorded positions even if it held no copy.
    #[serde(default)]
    pub parts: KeptDrawingParts,
}

/// A compacted room state: the whole document at one version.
///
/// A relay's journal only holds the tail after its compaction point; a client that resumes below
/// that point cannot be caught up by change sets, because the sets it missed are gone. The relay
/// hands such a client one snapshot instead, and a replica installs it wholesale through
/// [`Replica::apply_snapshot`]. It is not a change set: it does not move through
/// [`Replica::apply_remote`]'s one-at-a-time version rule, and it is never one a caller submits.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Snapshot {
    pub image: DocumentImage,
}

impl Snapshot {
    pub fn new(image: DocumentImage) -> Snapshot {
        Snapshot { image }
    }

    /// The JSON bytes a relay hands out as a frame.
    pub fn encode(&self) -> Result<Vec<u8>, ContractError> {
        serde_json::to_vec(self).map_err(|error| ContractError::Body(error.to_string()))
    }

    /// Read a frame as a snapshot. `None` means the bytes are not a snapshot (a change set, for
    /// example), so the caller falls through to [`ChangeSet::from_entry`].
    pub fn decode(bytes: &[u8]) -> Option<Snapshot> {
        serde_json::from_slice(bytes).ok()
    }
}

/// One operation in a change set.
///
/// [`Op::RestoreCell`] and [`Op::RestoreStructure`] are written by [`Replica::undo`] and
/// [`Replica::redo`] only; a caller submitting one gets [`EditError::ReservedOp`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum Op {
    Cell {
        sheet: SheetKey,
        at: CellRef,
        input: CellInput,
    },
    Merge {
        sheet: SheetKey,
        range: RangeRef,
    },
    Unmerge {
        sheet: SheetKey,
        range: RangeRef,
    },
    /// Apply a cell style. The style is a value, interned by the receiver, so two replicas never
    /// have to agree on style ids; `None` clears the cell to the default style.
    SetStyle {
        sheet: SheetKey,
        at: CellRef,
        style: Option<Style>,
    },
    /// Put or clear a cell picture. The cell's `#VALUE!` fallback is part of the same edit.
    SetPicture {
        sheet: SheetKey,
        at: CellRef,
        picture: Option<Arc<CellPicture>>,
    },
    /// Set or clear a Python cell's code. The code carries its kept result, so a receiver lays
    /// the same value out without running Python.
    SetPython {
        sheet: SheetKey,
        at: CellRef,
        py: Option<PyCode>,
    },
    RenameSheet {
        sheet: SheetKey,
        name: String,
    },
    AddSheet {
        key: SheetKey,
        name: String,
    },
    /// Insert `count` rows or columns before `at` (0-based).
    InsertLines {
        sheet: SheetKey,
        axis: Axis,
        at: u32,
        count: u32,
    },
    /// Delete `count` rows or columns starting at `at` (0-based).
    DeleteLines {
        sheet: SheetKey,
        axis: Axis,
        at: u32,
        count: u32,
    },
    /// Remove a sheet; references to it from other sheets become `#REF!`.
    DeleteSheet {
        sheet: SheetKey,
    },
    /// Move a sheet to `to` (0-based index in the order after removal, clamped to the last sheet).
    MoveSheet {
        sheet: SheetKey,
        to: u32,
    },
    RestoreCell {
        sheet: SheetKey,
        at: CellRef,
        cell: Option<Cell>,
        #[serde(default)]
        picture: Option<Arc<CellPicture>>,
    },
    /// Put a whole document image back; written by structural undo/redo only. Boxed because the
    /// image is far larger than every other variant.
    RestoreStructure {
        image: Box<DocumentImage>,
    },
}

impl Op {
    /// Whether the set changes the document's shape rather than only cell content.
    fn is_structural(&self) -> bool {
        !matches!(self, Op::Cell { .. } | Op::RestoreCell { .. } | Op::SetStyle { .. } | Op::SetPicture { .. } | Op::SetPython { .. })
    }
}

/// The clock and random stream of one ordered set's recalculation.
///
/// Volatile formulas (`NOW`, `TODAY`, `RAND`, `RANDBETWEEN`, `RANDARRAY`) read the host clock and
/// generator during evaluation. They are not a function of the workbook, so without a shared stamp
/// the author, the relay and every peer would draw different values. The author picks the stamp
/// when it builds the proposal and it travels in the ordered set; every replica seeds its
/// recalculation pass with it, so the same operations over the same pre-state give the same
/// values everywhere.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct Recalc {
    pub seed: u64,
    pub now: f64,
}

impl Recalc {
    /// A fresh stamp for a new set: the wall clock (through the platform clock, browser-safe),
    /// a process-wide counter and the author mixed into a seed.
    fn fresh(author: &str) -> Recalc {
        use std::hash::{Hash, Hasher};
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let count = NEXT.fetch_add(1, Ordering::Relaxed);
        let now = gridcraft_calc::now_serial();
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        author.hash(&mut hasher);
        let seed = mix_recalc_seed(now.to_bits() ^ count.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ hasher.finish().rotate_left(17));
        Recalc { seed, now }
    }

    /// The stamp for a set that carried none (an older writer): a function of its version only, so
    /// every replica that decodes the same set still seeds the same pass.
    fn for_version(version: u64) -> Recalc {
        Recalc { seed: mix_recalc_seed(version.wrapping_add(0x51_7C_C1_B7_27_22_0A_95)), now: 25569.0 }
    }
}

fn mix_recalc_seed(mut x: u64) -> u64 {
    x ^= x >> 30;
    x = x.wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x ^= x >> 27;
    x = x.wrapping_mul(0x94D0_49BB_1331_11EB);
    x ^= x >> 31;
    x | 1
}

/// The ordered unit of collaboration.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ChangeSet {
    /// The document version this set produces. Each replica applies `version == held + 1`.
    pub version: u64,
    /// Who wrote it. Undo and redo are per actor.
    pub actor: String,
    #[serde(default)]
    pub origin: Origin,
    pub ops: Vec<Op>,
    /// The clock and random stream the set's recalculation uses (see [`Recalc`]). Absent in sets
    /// written before it existed; those fall back to a stamp derived from the version.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recalc: Option<Recalc>,
}

impl ChangeSet {
    /// The contract's opaque command body carrying this set. The relay sequences and persists the
    /// body without reading it; only a GridCraft peer decodes the payload back.
    pub fn to_body(&self) -> Result<Body, ContractError> {
        let payload = serde_json::to_vec(self).map_err(|error| ContractError::Body(error.to_string()))?;
        Ok(Body::Command { scope: Scope::new(CHANGE_SCOPE), payload })
    }

    /// Read a body back, or refuse one that is not a GridCraft change set. A text (`Crdt`) or
    /// pass-through (`Frame`) body is refused by name, so one contract room can carry both the
    /// ordered command stream and text without one being mistaken for the other.
    pub fn from_body(body: &Body) -> Result<ChangeSet, ContractError> {
        match body {
            Body::Command { scope, payload } if scope.as_str() == CHANGE_SCOPE => {
                serde_json::from_slice(payload).map_err(|error| ContractError::Body(error.to_string()))
            }
            _ => Err(ContractError::Body("not a GridCraft change set".to_owned())),
        }
    }

    /// Read one relay entry. The relay's [`Sequence`] is the version, not a number the author
    /// wrote: a session assigns every ordered position, and a replayed entry therefore lands on
    /// the same version instead of moving the document.
    pub fn from_entry(entry: &Entry) -> Result<ChangeSet, ContractError> {
        Ok(Proposal::from_body(&entry.body)?.into_change(entry.sequence))
    }
}

/// An authored change set before the relay assigns its version.
///
/// The relay owns the ordered position, so a session sends a versionless proposal and receives
/// the [`Sequence`] it recorded; that sequence becomes [`ChangeSet::version`] on every peer that
/// reads the entry back. An offline [`Replica::author`] still numbers its own sets, so a document
/// can be edited and committed without a relay.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Proposal {
    /// Who wrote it. A relay session assigns the author from the authenticated session, never
    /// from the payload; the field is here so an offline author and a relay author build the same
    /// body.
    pub actor: String,
    #[serde(default)]
    pub origin: Origin,
    pub ops: Vec<Op>,
    /// The stamp the author will apply the set with (and every receiver will use).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recalc: Option<Recalc>,
}

impl Proposal {
    /// The contract's opaque command body carrying this proposal.
    pub fn to_body(&self) -> Result<Body, ContractError> {
        let payload = serde_json::to_vec(self).map_err(|error| ContractError::Body(error.to_string()))?;
        Ok(Body::Command { scope: Scope::new(CHANGE_SCOPE), payload })
    }

    /// Read a proposal back, or refuse a body that is not a GridCraft change set. A full
    /// [`ChangeSet`] body from an earlier writer also decodes: its self-numbered `version` is
    /// ignored, because only the relay's sequence counts.
    pub fn from_body(body: &Body) -> Result<Proposal, ContractError> {
        match body {
            Body::Command { scope, payload } if scope.as_str() == CHANGE_SCOPE => {
                serde_json::from_slice(payload).map_err(|error| ContractError::Body(error.to_string()))
            }
            _ => Err(ContractError::Body("not a GridCraft change set".to_owned())),
        }
    }

    /// Pair the proposal with the relay's sequence: the authoritative change set.
    pub fn into_change(self, sequence: Sequence) -> ChangeSet {
        ChangeSet { version: sequence.0, actor: self.actor, origin: self.origin, ops: self.ops, recalc: self.recalc }
    }
}

/// What applying a change set did.
#[derive(Clone, Debug, PartialEq)]
pub struct Applied {
    /// The version the document holds afterwards.
    pub version: u64,
    /// Cells whose content the set wrote or cleared. Dependents recalculated by the commit are not
    /// listed; read their values from the workbook.
    pub changed: Vec<(SheetKey, CellRef)>,
    /// The set renamed, added, merged or unmerged, so the document's shape changed.
    pub structural: bool,
    /// The set had already been applied (a replay after reconnect); nothing changed.
    pub duplicate: bool,
}

/// A saved `.xlsx` plus the session metadata that belongs beside it.
///
/// The cabinet stores only [`Commit::bytes`]; the version and the [`SheetKey`] order travel with
/// the file in the session envelope, so a peer that joins from a snapshot can keep addressing the
/// same sheets and replay only the sets after [`Commit::version`]. The key order cannot live inside
/// the workbook: the model has no stable sheet id, and a `.xlsx` handed to the cabinet must stay a
/// plain workbook.
///
/// The envelope also carries the cached result of each volatile formula (and its spill): a
/// `.xlsx` reader drops formula caches because opening the workbook recalculates them, so without
/// them a joiner would draw `NOW`/`RAND` again instead of keeping the room's values. A cabinet
/// that stores only `bytes` falls back to the deterministic per-version stamp.
#[derive(Clone, Debug, PartialEq)]
pub struct Commit {
    pub version: u64,
    pub keys: Vec<SheetKey>,
    pub bytes: Vec<u8>,
    pub volatile: Vec<VolatileCache>,
}

/// One volatile formula cell's cached result at commit time.
#[derive(Clone, Debug, PartialEq)]
pub struct VolatileCache {
    pub sheet: SheetKey,
    pub at: CellRef,
    pub value: Value,
    /// The spill range the anchor filled, and the spilled cells' values (`None` when it spilled
    /// nowhere).
    pub spill_range: Option<RangeRef>,
    pub spill: Vec<(CellRef, Value)>,
}

/// Why a commit could not be written or read back.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum CommitError {
    #[error("the workbook could not be written as .xlsx: {0}")]
    Write(String),
    #[error("the .xlsx snapshot could not be read: {0}")]
    Read(String),
    #[error("the snapshot has {sheets} sheets but the session has {keys} keys")]
    KeyCount { sheets: usize, keys: usize },
}

/// Why a change set cannot be applied.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum ApplyError {
    #[error("the document has no sheet with key {0:?}")]
    UnknownSheet(SheetKey),
    #[error("sheet key {0:?} is already in use")]
    SheetKeyInUse(SheetKey),
    #[error("a sheet name must not be blank")]
    BlankSheetName,
    #[error("sheet name {name:?} is not allowed: {why}")]
    SheetName { name: String, why: String },
    #[error("the workbook structure is protected")]
    ProtectedStructure,
    #[error("a merged range must cover more than one cell")]
    SingleCellMerge,
    #[error("a merged range can cover at most 1,000,000 cells")]
    MergeTooLarge,
    #[error("cell {0} is outside the sheet")]
    InvalidCell(CellRef),
    #[error("range {0} is outside the sheet")]
    InvalidRange(RangeRef),
    #[error("a line count must be at least one")]
    EmptyLines,
    #[error("inserting {count} lines at {at} would extend past the end of the sheet")]
    LinesPastEnd { at: u32, count: u32 },
    #[error("line {0} is outside the sheet")]
    InvalidLine(u32),
    #[error("a workbook must keep at least one visible sheet")]
    LastSheet,
    #[error("version gap: the document is at {current}, the change set is {got}")]
    VersionGap { current: u64, got: u64 },
    #[error("actor {0:?} is not in the session")]
    NotInSession(String),
    #[error("actor {0:?} has no write permission in this session")]
    Forbidden(String),
    #[error("undo and redo operations are built by the replica, not by a caller")]
    ReservedOp,
    #[error("the structural image records version {image} and cannot be applied by the change set at {set}")]
    Stale { image: u64, set: u64 },
    #[error("this change set cannot be carried faithfully: {0}")]
    Unsupported(String),
}

/// Why a relay submission failed.
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum SubmitError {
    #[error(transparent)]
    Edit(#[from] EditError),
    #[error(transparent)]
    Contract(#[from] ContractError),
    #[error("the relay refused the set: {0}")]
    Session(#[from] SessionError),
    #[error("the relay sequenced this set at {got} while the document is at {current}; replay the missing tail or reload a snapshot")]
    Gap { current: u64, got: u64 },
}

/// Why a relay entry could not be read or applied.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum EntryError {
    #[error(transparent)]
    Contract(#[from] ContractError),
    #[error(transparent)]
    Apply(#[from] ApplyError),
}

/// Why a local edit failed.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum EditError {
    #[error("a viewer cannot edit a shared workbook")]
    Viewer,
    #[error("there is nothing to undo")]
    NothingToUndo,
    #[error("there is nothing to redo")]
    NothingToRedo,
    #[error("cell {at} on sheet {sheet:?} changed on another replica")]
    CellChanged { sheet: SheetKey, at: CellRef },
    #[error("the document changed after the structural edit, so its image no longer fits")]
    StructureChanged,
    #[error("undo and redo operations are built by the replica, not by a caller")]
    ReservedOp,
    #[error(transparent)]
    Apply(#[from] ApplyError),
}

/// A workbook plus the session map from [`SheetKey`] to sheet index and the version it holds.
///
/// The calculation state lives here too: the dependency graph [`Calc`] built for `wb` is kept
/// between sets, so a content set recalculates its own cells and their dependents instead of the
/// whole workbook. It is `None` while the workbook has never been calculated here — a document
/// built straight from a [`Workbook`] — and the first set then builds it with a full pass.
#[derive(Clone, Debug)]
pub struct Document {
    wb: Workbook,
    keys: Vec<SheetKey>,
    version: u64,
    calc: Option<Calc>,
}

impl Document {
    pub fn new(wb: Workbook) -> Document {
        let keys = (0..wb.sheets.len()).map(|i| SheetKey(i as u64)).collect();
        Document { wb, keys, version: 0, calc: None }
    }

    pub fn workbook(&self) -> &Workbook {
        &self.wb
    }

    pub fn version(&self) -> u64 {
        self.version
    }

    pub fn sheet_keys(&self) -> &[SheetKey] {
        &self.keys
    }

    /// The key for a sheet name, case-insensitively as the workbook resolves it.
    pub fn sheet_key(&self, name: &str) -> Option<SheetKey> {
        self.wb.sheet_index(name).and_then(|i| self.keys.get(i).copied())
    }

    pub fn sheet_key_at(&self, index: usize) -> Option<SheetKey> {
        self.keys.get(index).copied()
    }

    pub fn sheet_name(&self, key: SheetKey) -> Option<&str> {
        self.wb.sheet(self.index(key)?).map(|sheet| sheet.name.as_str())
    }

    /// The document as it stands, for a structural history step.
    ///
    /// The image carries each sheet's kept drawing parts and their raw anchors alongside the
    /// workbook, so a structural undo can recreate or move them. A sheet whose anchors cannot be
    /// read carries none: the line edit that takes this image refuses the same malformed anchor
    /// before it can be recorded.
    pub fn image(&self) -> DocumentImage {
        let kept = self
            .keys
            .iter()
            .zip(&self.wb.sheets)
            .filter_map(|(key, sheet)| {
                let drawings = gridcraft_xlsx::snapshot_kept_drawings(sheet).ok()?;
                let parts = gridcraft_xlsx::snapshot_kept_parts(sheet);
                if drawings.is_empty() && parts.is_empty() {
                    return None;
                }
                Some(SheetKeptDrawings { key: *key, drawings, parts })
            })
            .collect();
        DocumentImage { workbook: self.wb.clone(), keys: self.keys.clone(), version: self.version, kept }
    }

    /// A key for a newly added sheet. Only the author of the add chooses it; every replica receives
    /// it in the change set.
    pub fn next_sheet_key(&self) -> SheetKey {
        SheetKey(self.keys.iter().map(|key| key.0).max().map_or(0, |max| max.saturating_add(1)))
    }

    /// A cell's value, or [`Value::Empty`] when the cell is blank.
    pub fn value(&self, key: SheetKey, a1: &str) -> Option<Value> {
        let at = CellRef::parse(a1)?;
        let sheet = self.wb.sheet(self.index(key)?)?;
        Some(sheet.value(at))
    }

    pub fn cell(&self, key: SheetKey, at: CellRef) -> Option<&Cell> {
        self.wb.sheet(self.index(key)?).and_then(|sheet| sheet.cell(at))
    }

    /// A cell as the formula bar would show it: `=formula` for a formula, the text of a text
    /// value, and the displayed value otherwise. `None` for an unknown sheet.
    pub fn input_text(&self, key: SheetKey, at: CellRef) -> Option<String> {
        Some(input_of(self.cell(key, at)?))
    }

    /// A rectangular block as the text surface carries it: rows separated by `\n`, cells by `\t`.
    /// `None` for an unknown sheet.
    pub fn range_input_text(&self, key: SheetKey, range: RangeRef) -> Option<String> {
        let sheet = self.wb.sheet(self.index(key)?)?;
        let mut rows = Vec::with_capacity(range.height() as usize);
        for row in range.start.row..=range.end.row {
            let mut cells = Vec::with_capacity(range.width() as usize);
            for col in range.start.col..=range.end.col {
                let at = CellRef::new(row, col);
                cells.push(sheet.cell(at).map(input_of).unwrap_or_default());
            }
            rows.push(cells.join("\t"));
        }
        Some(rows.join("\n"))
    }

    fn picture(&self, key: SheetKey, at: CellRef) -> Option<Arc<CellPicture>> {
        self.wb.sheet(self.index(key)?).and_then(|sheet| sheet.cell_pictures.get(&at).cloned())
    }

    fn index(&self, key: SheetKey) -> Option<usize> {
        self.keys.iter().position(|known| *known == key)
    }

    fn apply_ops(&mut self, version: u64, ops: &[Op], recalc: Option<&Recalc>) -> Result<Applied, ApplyError> {
        let stamp = recalc.copied().unwrap_or_else(|| Recalc::for_version(version));
        let mut wb = self.wb.clone();
        let mut keys = self.keys.clone();
        let mut changed = Vec::new();
        let mut structural = false;
        // The structural edit as recalculation sees it, when the set is one: the graph then
        // follows the cells instead of being rebuilt from every formula.
        let mut moves = Vec::new();
        // A line set rewrites references through the graph's answer: only the formulas the edit
        // can reach are adjusted, not every formula in the workbook, and the adjusted formulas
        // keep their text pending (see `FormulaText`). A set that is not a single line edit (or a
        // document without a graph) keeps the wholesale rewrite.
        let rewrite_plan = match (ops, self.calc.as_ref()) {
            ([op], Some(calc)) => match op {
                Op::InsertLines { sheet, axis, at, count } => {
                    let index = sheet_index(&keys, *sheet)?;
                    Some(line_rewrite_plan(calc, &wb, index, axis.adjust(), *at, *count, true))
                }
                Op::DeleteLines { sheet, axis, at, count } => {
                    let index = sheet_index(&keys, *sheet)?;
                    // Deleting past the last line removes up to the end of the sheet, as the
                    // rewrite and the graph below both see it.
                    let count = (*count).min(axis.limit().saturating_sub(*at));
                    Some(line_rewrite_plan(calc, &wb, index, axis.adjust(), *at, count, false))
                }
                _ => None,
            },
            _ => None,
        };
        for op in ops {
            match op {
                Op::Cell { sheet, at, input } => {
                    let index = sheet_index(&keys, *sheet)?;
                    write_cell(&mut wb, *sheet, index, *at, input)?;
                    changed.push((*sheet, *at));
                }
                Op::Merge { sheet, range } => {
                    let index = sheet_index(&keys, *sheet)?;
                    let cleared = merge(&mut wb, *sheet, index, *range)?;
                    changed.extend(cleared.into_iter().map(|at| (*sheet, at)));
                    structural = true;
                }
                Op::Unmerge { sheet, range } => {
                    let index = sheet_index(&keys, *sheet)?;
                    unmerge(&mut wb, *sheet, index, *range)?;
                    structural = true;
                }
                Op::SetStyle { sheet, at, style } => {
                    let index = sheet_index(&keys, *sheet)?;
                    if !at.is_valid() {
                        return Err(ApplyError::InvalidCell(*at));
                    }
                    // Style ids are workbook-local: carry the style and intern it here.
                    let id = match style {
                        Some(style) => wb.styles.intern(style.clone()),
                        None => StyleId::DEFAULT,
                    };
                    wb.sheet_mut(index).ok_or(ApplyError::UnknownSheet(*sheet))?.set_style(*at, id);
                    changed.push((*sheet, *at));
                }
                Op::SetPicture { sheet, at, picture } => {
                    let index = sheet_index(&keys, *sheet)?;
                    if !at.is_valid() {
                        return Err(ApplyError::InvalidCell(*at));
                    }
                    let target = wb.sheet_mut(index).ok_or(ApplyError::UnknownSheet(*sheet))?;
                    match picture {
                        Some(picture) => target.set_picture(*at, Arc::clone(picture)),
                        None => {
                            target.cell_pictures.remove(at);
                        }
                    }
                    changed.push((*sheet, *at));
                }
                Op::SetPython { sheet, at, py } => {
                    let index = sheet_index(&keys, *sheet)?;
                    if !at.is_valid() {
                        return Err(ApplyError::InvalidCell(*at));
                    }
                    let target = wb.sheet_mut(index).ok_or(ApplyError::UnknownSheet(*sheet))?;
                    // A Python cell is its code plus the kept result; `set_cell` would drop a
                    // picture, so write the store directly.
                    let mut cell = target.cells.get(*at).cloned().unwrap_or_default();
                    match py {
                        Some(code) => {
                            cell.value = code.result_value().unwrap_or(Value::Empty);
                            cell.formula = None;
                            cell.py = Some(Arc::new(code.clone()));
                        }
                        None => cell.py = None,
                    }
                    target.cells.set(*at, cell);
                    changed.push((*sheet, *at));
                }
                Op::RenameSheet { sheet, name } => {
                    let index = sheet_index(&keys, *sheet)?;
                    rename_sheet(&mut wb, *sheet, index, name)?;
                    structural = true;
                    // A rename moves no cell and no sheet index: the references were rewritten to
                    // resolve to the very same areas, so there is nothing to recalculate.
                }
                Op::AddSheet { key, name } => {
                    add_sheet(&mut wb, &mut keys, *key, name)?;
                    structural = true;
                    moves.push(Edit::SheetAdded);
                }
                Op::InsertLines { sheet, axis, at, count } => {
                    let index = sheet_index(&keys, *sheet)?;
                    insert_lines(&mut wb, &keys, *sheet, *axis, *at, *count, rewrite_plan.as_deref())?;
                    structural = true;
                    moves.push(Edit::Lines { sheet: index, axis: axis.adjust(), at: *at, count: *count, insert: true });
                }
                Op::DeleteLines { sheet, axis, at, count } => {
                    let index = sheet_index(&keys, *sheet)?;
                    delete_lines(&mut wb, &keys, *sheet, *axis, *at, *count, rewrite_plan.as_deref())?;
                    structural = true;
                    // Deleting past the last line removes up to the end of the sheet, as the sheet
                    // does; the graph follows the same clamped count.
                    let count = (*count).min(axis.limit().saturating_sub(*at));
                    moves.push(Edit::Lines { sheet: index, axis: axis.adjust(), at: *at, count, insert: false });
                }
                Op::DeleteSheet { sheet } => {
                    let index = sheet_index(&keys, *sheet)?;
                    delete_sheet(&mut wb, &mut keys, *sheet)?;
                    structural = true;
                    moves.push(Edit::SheetRemoved { index });
                }
                Op::MoveSheet { sheet, to } => {
                    let index = sheet_index(&keys, *sheet)?;
                    let len = keys.len();
                    let at = (*to as usize).min(len.saturating_sub(1));
                    move_sheet(&mut wb, &mut keys, *sheet, *to)?;
                    structural = true;
                    if at != index {
                        moves.push(Edit::SheetMoved { from: index, to: at });
                    }
                }
                Op::RestoreCell { sheet, at, cell, picture } => {
                    let index = sheet_index(&keys, *sheet)?;
                    restore_cell(&mut wb, *sheet, index, *at, cell, picture)?;
                    changed.push((*sheet, *at));
                }
                Op::RestoreStructure { image } => {
                    // An image is an absolute state. It can only be one the document has already
                    // been through, so an image recorded at or after this set is stale: it is not
                    // the inverse of anything the receiver holds.
                    if image.version >= version {
                        return Err(ApplyError::Stale { image: image.version, set: version });
                    }
                    let mut restored = image.workbook.clone();
                    // Kept file content and file ids are a local read of the file, not document
                    // state: they are not on the wire and an image cannot restore them. The
                    // receiver keeps its own per key, so applying a peer's structural step never
                    // drops unmodelled parts it holds.
                    keep_local_provenance(&mut restored, &image.keys, &wb, &keys);
                    // The image carries the kept drawing parts themselves, so an undo recreates a
                    // drawing this replica never held. Install them first (they already sit at the
                    // recorded anchors), then move any leftover local parts to the same positions.
                    restore_kept_parts(&mut restored, &image.keys, &image.kept);
                    restore_kept_anchors(&mut restored, &image.keys, &image.kept)?;
                    wb = restored;
                    keys = image.keys.clone();
                    structural = true;
                }
            }
        }
        if self.calc.is_none() {
            recalc_all(&mut self.calc, &mut wb, Some(&stamp));
        } else if moves.is_empty() {
            // Nothing moved: a content set writes cells, and a merge or a rename changes cells or
            // names in place. The graph already holds every formula, so the changed cells and what
            // reads them are what the calculation owes.
            let keys_changed: Vec<Key> = changed.iter().filter_map(|(sheet, at)| sheet_index(&keys, *sheet).ok().map(|index| (index, *at))).collect();
            if !keys_changed.is_empty()
                && let Some(calc) = self.calc.as_mut()
            {
                calc.seed_recalc(stamp.seed, stamp.now);
                calc.cells_changed(&mut wb, &keys_changed);
                calc.end_recalc();
            }
        } else if ops.len() == 1 && moves.len() == 1 {
            // The set is one structural edit: the graph follows the cells, so the formulas outside
            // the move keep their nodes. A set that both moves and writes cells is left to the
            // wholesale pass, which is also the safety net for a spilled sheet.
            let patched = self.calc.as_mut().is_some_and(|calc| {
                calc.seed_recalc(stamp.seed, stamp.now);
                let patched = calc.restructure(&mut wb, moves[0].clone());
                calc.end_recalc();
                patched
            });
            if !patched {
                recalc_all(&mut self.calc, &mut wb, Some(&stamp));
            }
        } else {
            recalc_all(&mut self.calc, &mut wb, Some(&stamp));
        }
        self.wb = wb;
        self.keys = keys;
        self.version = version;
        Ok(Applied { version, changed, structural, duplicate: false })
    }
}

/// One engine [`gridcraft_model::Workbook`] kept in step with an ordered session.
#[derive(Clone, Debug)]
pub struct Replica {
    actor: String,
    role: Role,
    doc: Document,
    history: History,
}

/// Per-user undo/redo history.
///
/// RFC-0020 assigns every ordered set an author and keeps undo per user. A session that relays
/// several people through one authoritative replica therefore keys the stacks by the set's author:
/// [`Replica::undo_as`] and [`Replica::redo_as`] touch only the requesting user's last step, while
/// [`Replica::author_as`] records under that user and not under the replica's default actor.
#[derive(Clone, Debug, Default)]
struct History {
    users: BTreeMap<String, UserHistory>,
}

#[derive(Clone, Debug, Default)]
struct UserHistory {
    undo: Vec<Step>,
    redo: Vec<Step>,
}

impl History {
    fn user(&mut self, actor: &str) -> &mut UserHistory {
        self.users.entry(actor.to_owned()).or_default()
    }

    /// Record a local step for `actor`; a new local write invalidates only that user's redo.
    fn record(&mut self, actor: &str, step: Step) {
        let user = self.user(actor);
        user.undo.push(step);
        user.redo.clear();
    }

    /// A remote write changes the state every user's redo would return to, so it clears all redo
    /// stacks. Undo stacks survive for the cell-level [`CellState::peer_touched`] check.
    fn clear_all_redo(&mut self) {
        for user in self.users.values_mut() {
            user.redo.clear();
        }
    }

    /// A remote structural set invalidates every image, so every user's history starts over.
    fn clear(&mut self) {
        self.users.clear();
    }

    /// Mark every recorded cell step a remote set wrote, for every user.
    ///
    /// The cells a user's steps recorded and the cells one set changed can each run to a hundred
    /// thousand on the big workbook, so a set at or above [`TOUCH_INDEX_MIN`] is indexed once and
    /// the recorded steps are walked once. Scanning the set per recorded cell made a peer's mass
    /// paste cost `recorded × changed` comparisons (`adapters.md` §Next 17; measured by
    /// `tests/history_touch.rs`). A handful of edits stays a scan: the common set is one cell, and
    /// a table for one key costs more than the comparisons.
    fn mark_touched(&mut self, changed: &[(SheetKey, CellRef)]) {
        if changed.is_empty() || self.users.is_empty() {
            return;
        }
        let touched: Option<HashSet<(SheetKey, CellRef)>> = (changed.len() >= TOUCH_INDEX_MIN).then(|| changed.iter().copied().collect());
        for user in self.users.values_mut() {
            for state in user.undo.iter_mut().flat_map(Step::cell_states).flatten() {
                let hit = match &touched {
                    Some(index) => index.contains(&(state.sheet, state.at)),
                    None => changed.iter().any(|(sheet, at)| state.sheet == *sheet && state.at == *at),
                };
                if hit {
                    state.peer_touched = true;
                }
            }
        }
    }
}

/// One undoable step: either the cell states a content-only set touched, or the document images a
/// structural set produced.
#[derive(Clone, Debug)]
enum Step {
    Cells(Vec<CellState>),
    Structure { before: Box<DocumentImage>, after: Box<DocumentImage> },
}

impl Step {
    fn cell_states(&mut self) -> Option<&mut Vec<CellState>> {
        match self {
            Step::Cells(states) => Some(states),
            Step::Structure { .. } => None,
        }
    }
}

#[derive(Clone, Debug)]
struct CellState {
    sheet: SheetKey,
    at: CellRef,
    before: Option<Cell>,
    /// The picture `set_cell` removes when the edit replaces the cell. It is not part of the
    /// [`Cell`], so undo has to carry it separately or the picture is lost.
    before_picture: Option<Arc<CellPicture>>,
    after: Option<Cell>,
    /// A peer has written this cell since the step was recorded, even if the value it holds now
    /// happens to equal the recorded one again.
    peer_touched: bool,
}

/// A cell as it was before one operation of a local edit.
#[derive(Clone, Debug)]
struct CellSnapshot {
    sheet: SheetKey,
    at: CellRef,
    cell: Option<Cell>,
    picture: Option<Arc<CellPicture>>,
}

impl Replica {
    pub fn new(actor: impl Into<String>, role: Role, workbook: Workbook) -> Replica {
        Replica { actor: actor.into(), role, doc: Document::new(workbook), history: History::default() }
    }

    /// An empty single-sheet workbook, the state a replica joins a session with.
    pub fn blank(actor: impl Into<String>, role: Role) -> Replica {
        Replica::new(actor, role, Workbook::new())
    }

    /// Join from a compacted snapshot: read the workbook back, keep the session's sheet keys and
    /// version, and recalculate so the caches match the formulas. A joiner starts without local
    /// history; a client that reconnects while holding its own replica uses [`Replica::reconnect`]
    /// instead and keeps the history it has.
    pub fn from_commit(actor: impl Into<String>, role: Role, commit: Commit) -> Result<Replica, CommitError> {
        let (mut wb, _) = gridcraft_xlsx::read_xlsx(&commit.bytes).map_err(|error| CommitError::Read(error.to_string()))?;
        if commit.keys.len() != wb.sheets.len() {
            return Err(CommitError::KeyCount { sheets: wb.sheets.len(), keys: commit.keys.len() });
        }
        // A `.xlsx` reader drops cached formula results (opening the workbook recalculates them).
        // Put the volatile cells' caches back before the pass, so the pass keeps them and every
        // dependent formula reads the room's values instead of drawing a new clock or random
        // number.
        for cache in &commit.volatile {
            let Some(si) = commit.keys.iter().position(|key| *key == cache.sheet) else { continue };
            let Some(sheet) = wb.sheet_mut(si) else { continue };
            if let Some(cell) = sheet.cells.value_mut(cache.at) {
                cell.value = cache.value.clone();
            }
            if let Some(range) = cache.spill_range {
                if let Some(old) = sheet.spill_ranges.remove(&cache.at) {
                    for cell in old.iter() {
                        sheet.spill.remove(&cell);
                    }
                }
                sheet.spill_ranges.insert(cache.at, range);
                for (cell, value) in &cache.spill {
                    sheet.spill.insert(*cell, value.clone());
                }
            }
        }
        let mut doc = Document::new(wb);
        // Any volatile formula without a cache (or a spill the reader dropped) lays its result out
        // again: seed that pass from the commit's version so every joiner opening the same commit
        // draws the same values.
        let stamp = Recalc::for_version(commit.version);
        recalc_all(&mut doc.calc, &mut doc.wb, Some(&stamp));
        doc.keys = commit.keys;
        doc.version = commit.version;
        Ok(Replica { actor: actor.into(), role, doc, history: History::default() })
    }

    pub fn actor(&self) -> &str {
        &self.actor
    }

    pub fn role(&self) -> Role {
        self.role
    }

    pub fn document(&self) -> &Document {
        &self.doc
    }

    pub fn workbook(&self) -> &Workbook {
        self.doc.workbook()
    }

    pub fn version(&self) -> u64 {
        self.doc.version()
    }

    /// A cell as the formula bar would show it, through the document's sheet key.
    pub fn input_text(&self, sheet: SheetKey, at: &str) -> Option<String> {
        let at = CellRef::parse(at)?;
        self.doc.input_text(sheet, at)
    }

    /// A rectangular block as the text surface carries it.
    pub fn range_input_text(&self, sheet: SheetKey, range: &str) -> Option<String> {
        let range = RangeRef::parse(range)?;
        self.doc.range_input_text(sheet, range)
    }

    /// Apply a resolved text to one cell outside the ordered journal.
    ///
    /// The text surface is lock-free, so this write moves no version: the cell is written and the
    /// workbook recalculated exactly as an ordered cell write would be. It is the room's local
    /// mirror of a text the relay's engine resolved, not a substitute for the ordered feed.
    pub fn apply_cell_text(&mut self, sheet: SheetKey, at: &str, text: &str) -> Result<(), ApplyError> {
        let at = CellRef::parse(at).ok_or(ApplyError::InvalidCell(CellRef::default()))?;
        let index = self.doc.index(sheet).ok_or(ApplyError::UnknownSheet(sheet))?;
        write_cell(&mut self.doc.wb, sheet, index, at, &CellInput::Auto(text.to_owned()))?;
        // A single cell is a content write like any other: the text surface no longer pays the
        // whole workbook for each resolved text.
        let changed = [(index, at)];
        recalc_changed(&mut self.doc.calc, &mut self.doc.wb, &changed);
        Ok(())
    }

    /// Apply a resolved tab-separated block to a range outside the ordered journal. Rows past the
    /// range's height and cells past its width are ignored, so a longer text never spills.
    pub fn apply_range_text(&mut self, sheet: SheetKey, range: &str, text: &str) -> Result<(), ApplyError> {
        let range = RangeRef::parse(range).ok_or_else(|| ApplyError::InvalidRange(RangeRef::new(CellRef::default(), CellRef::default())))?;
        let index = self.doc.index(sheet).ok_or(ApplyError::UnknownSheet(sheet))?;
        let mut wb = self.doc.wb.clone();
        for (row, line) in text.split('\n').enumerate() {
            if row as u32 >= range.height() {
                break;
            }
            for (col, input) in line.split('\t').enumerate() {
                if col as u32 >= range.width() {
                    break;
                }
                let at = CellRef::new(range.start.row + row as u32, range.start.col + col as u32);
                write_cell(&mut wb, sheet, index, at, &CellInput::Auto(input.to_owned()))?;
            }
        }
        recalc_all(&mut self.doc.calc, &mut wb, None);
        self.doc.wb = wb;
        Ok(())
    }

    /// Save the current document as a `.xlsx` commit, with the session version and key order that
    /// the caller keeps beside the bytes. The cabinet receives only [`Commit::bytes`].
    pub fn commit(&self) -> Result<Commit, CommitError> {
        let volatile: Vec<VolatileCache> = self
            .doc
            .calc
            .as_ref()
            .map(Calc::volatile_cells)
            .unwrap_or_default()
            .into_iter()
            .filter_map(|(si, at)| {
                let key = *self.doc.keys.get(si)?;
                let sheet = self.doc.wb.sheet(si)?;
                let cell = sheet.cell(at)?;
                if cell.value == Value::Empty {
                    return None;
                }
                let spill_range = sheet.spill_ranges.get(&at).copied();
                let spill = spill_range
                    .map(|range| {
                        range
                            .iter()
                            .filter(|cell| *cell != at)
                            .filter_map(|cell| sheet.spill.get(&cell).cloned().map(|value| (cell, value)))
                            .collect()
                    })
                    .unwrap_or_default();
                Some(VolatileCache { sheet: key, at, value: cell.value.clone(), spill_range, spill })
            })
            .collect();
        let bytes = gridcraft_xlsx::write_xlsx(&self.doc.wb).map_err(|error| CommitError::Write(error.to_string()))?;
        Ok(Commit { version: self.doc.version(), keys: self.doc.keys.clone(), bytes, volatile })
    }

    pub fn value(&self, sheet: SheetKey, a1: &str) -> Option<Value> {
        self.doc.value(sheet, a1)
    }

    pub fn sheet_name(&self, sheet: SheetKey) -> Option<&str> {
        self.doc.sheet_name(sheet)
    }

    /// The session's sheet-key order, as a commit or a peer sees it.
    pub fn sheet_keys(&self) -> &[SheetKey] {
        self.doc.sheet_keys()
    }

    pub fn sheet_key(&self, name: &str) -> Option<SheetKey> {
        self.doc.sheet_key(name)
    }

    pub fn next_sheet_key(&self) -> SheetKey {
        self.doc.next_sheet_key()
    }

    /// Writes this replica's next change set: it is applied locally and returned for the room to
    /// broadcast. A viewer is refused here; a remote viewer still receives what others write
    /// through [`Replica::apply_remote`].
    pub fn author(&mut self, ops: Vec<Op>) -> Result<ChangeSet, EditError> {
        let actor = self.actor.clone();
        self.author_as(&actor, ops)
    }

    /// Writes a change set as `actor`, applying it to this replica. A session that relays several
    /// users through one authoritative replica calls this with the identity it authenticated; the
    /// step is recorded in that user's history only.
    ///
    /// The role checked is the replica's, because a session that shares one document has already
    /// resolved the role for the connection; a client that authors for itself uses [`Replica::author`].
    pub fn author_as(&mut self, actor: &str, ops: Vec<Op>) -> Result<ChangeSet, EditError> {
        let version = self.doc.version().saturating_add(1);
        self.author_at_with(actor, ops, version, Some(Recalc::fresh(actor)))
    }

    /// Writes the next change set at the version an authoritative relay assigned it.
    ///
    /// A relay owns the document's ordered positions: it hands a versionless proposal the next
    /// one, so the author applies the same operations at exactly that version instead of inventing
    /// a local counter. The version must be the document's next position; anything else means the
    /// replica and the relay disagree, and nothing is written.
    pub fn author_at(&mut self, actor: &str, ops: Vec<Op>, version: u64) -> Result<ChangeSet, EditError> {
        self.author_at_with(actor, ops, version, Some(Recalc::fresh(actor)))
    }

    /// Writes the next change set at `version` with the recalculation stamp `recalc` (the one a
    /// proposal carried, or `None` to derive it from the version). The relay calls this with the
    /// proposal's stamp so its own replica, the author and every peer compute the same volatile
    /// results.
    pub fn author_at_with(&mut self, actor: &str, ops: Vec<Op>, version: u64, recalc: Option<Recalc>) -> Result<ChangeSet, EditError> {
        if !self.role.can_write() {
            return Err(EditError::Viewer);
        }
        if ops.iter().any(is_reserved) {
            return Err(EditError::ReservedOp);
        }
        let current = self.doc.version();
        if version != current.saturating_add(1) {
            return Err(ApplyError::VersionGap { current, got: version }.into());
        }
        self.apply_local(actor, ops, version, Origin::Edit, recalc)
    }

    /// Writes and relays one change set: the relay assigns the ordered position that becomes the
    /// set's version.
    ///
    /// A session acquires the change scope for the one command, submits the versionless
    /// [`Proposal`], gets the relay's [`Sequence`] and applies the same operations locally at that
    /// version, so the author and every peer that reads the entry back agree on it. If the relay
    /// sequenced the set past the document's next position, nothing is applied: the set is
    /// already in the relay history, and the caller replays the missing tail (or reloads a
    /// [`Commit`] snapshot) before continuing. The role is checked here and again by the relay.
    pub fn submit<S: Session + ?Sized>(
        &mut self,
        relay: &S,
        document: &DocumentId,
        session: &SessionId,
        actor: &str,
        ops: Vec<Op>,
    ) -> Result<ChangeSet, SubmitError> {
        let (body, recalc) = self.proposal(actor, ops.clone())?;
        let scope = Scope::new(CHANGE_SCOPE);
        relay.acquire(document, session, &scope, CHANGE_LOCK_MS)?;
        let sequenced = relay.submit(document, session, body);
        // The relay keeps the lock per session; releasing it after the one command keeps the
        // stream serialised without tying the scope to a long-lived connection.
        let released = relay.release(document, session, &scope);
        let sequence = sequenced?;
        released?;
        self.apply_sequenced_with(actor, ops, sequence.0, Some(recalc))
    }

    /// The versionless body a client sends to the relay for these operations. A transport that
    /// awaits its socket (the browser room) sends this and applies the relay's answer through
    /// [`Replica::apply_sequenced`], exactly as [`Replica::submit`] does over a blocking one.
    pub fn proposal(&self, actor: &str, ops: Vec<Op>) -> Result<(Body, Recalc), SubmitError> {
        if !self.role.can_write() {
            return Err(EditError::Viewer.into());
        }
        if ops.iter().any(is_reserved) {
            return Err(EditError::ReservedOp.into());
        }
        let recalc = Recalc::fresh(actor);
        let body = Proposal { actor: actor.to_owned(), origin: Origin::Edit, ops, recalc: Some(recalc) }.to_body()?;
        Ok((body, recalc))
    }

    /// Apply the operations the relay sequenced at `version`. A set the relay placed past the
    /// document's next position is a gap and applies nothing; the caller replays the tail.
    pub fn apply_sequenced(&mut self, actor: &str, ops: Vec<Op>, version: u64) -> Result<ChangeSet, SubmitError> {
        self.apply_sequenced_with(actor, ops, version, None)
    }

    /// Apply a relay-sequenced set with the recalculation stamp its proposal carried, so the
    /// author's local values match the relay's and every peer's (see [`Recalc`]).
    pub fn apply_sequenced_with(&mut self, actor: &str, ops: Vec<Op>, version: u64, recalc: Option<Recalc>) -> Result<ChangeSet, SubmitError> {
        if !self.role.can_write() {
            return Err(EditError::Viewer.into());
        }
        if ops.iter().any(is_reserved) {
            return Err(EditError::ReservedOp.into());
        }
        let current = self.doc.version();
        if version != current.saturating_add(1) {
            return Err(SubmitError::Gap { current, got: version });
        }
        Ok(self.apply_local(actor, ops, version, Origin::Edit, recalc)?)
    }

    /// Apply one set locally at `version`, recording its undo step for `actor`. The caller has
    /// already validated the role and the reserved operations.
    fn apply_local(&mut self, actor: &str, ops: Vec<Op>, version: u64, origin: Origin, recalc: Option<Recalc>) -> Result<ChangeSet, EditError> {
        let recalc = recalc.unwrap_or_else(|| Recalc::for_version(version));
        let structural = ops.iter().any(Op::is_structural);
        let undoable = !ops.is_empty() && !structural;
        let before = if structural { Some(self.doc.image()) } else { None };
        let snapshots = if undoable { self.capture(&ops) } else { Vec::new() };
        self.doc.apply_ops(version, &ops, Some(&recalc))?;
        if structural {
            // A structural edit is recorded as an image pair: cells cannot express a deleted row,
            // and references in other sheets have already been rewritten.
            let before = before.unwrap_or_else(|| self.doc.image());
            let after = self.doc.image();
            self.history.record(actor, Step::Structure { before: Box::new(before), after: Box::new(after) });
        } else if undoable && !snapshots.is_empty() {
            // A set of style, picture or Python edits alone has no cell state to invert through
            // this history; the app's own command history owns those, and the feed replays them.
            let states = snapshots
                .into_iter()
                .map(|snapshot| CellState {
                    sheet: snapshot.sheet,
                    at: snapshot.at,
                    before: snapshot.cell,
                    before_picture: snapshot.picture,
                    after: normalize(self.doc.cell(snapshot.sheet, snapshot.at).cloned()),
                    peer_touched: false,
                })
                .collect();
            self.history.record(actor, Step::Cells(states));
        }
        Ok(ChangeSet { version, actor: actor.to_owned(), origin, ops, recalc: Some(recalc) })
    }

    /// Applies an ordered change set from another replica (or its own echoed one). A version at or
    /// below the document's is a replay and does nothing; a gap is refused rather than filled by
    /// guessing.
    pub fn apply_remote(&mut self, change: &ChangeSet) -> Result<Applied, ApplyError> {
        if change.version <= self.doc.version() {
            return Ok(Applied { version: self.doc.version(), changed: Vec::new(), structural: false, duplicate: true });
        }
        if change.version != self.doc.version().saturating_add(1) {
            return Err(ApplyError::VersionGap { current: self.doc.version(), got: change.version });
        }
        let applied = self.doc.apply_ops(change.version, &change.ops, change.recalc.as_ref())?;
        // Any remote write invalidates every user's redo: the state it would return to is gone.
        self.history.clear_all_redo();
        if applied.structural {
            // A remote rename retargets the references saved in history (a formula that named the
            // old sheet would come back as `#REF!`), and an insert or delete moves the cells a
            // step holds. No user's history describes the document any more, so it starts over;
            // a local structural step survives a peer's content write and is refused by its image
            // if that write moved anything.
            self.history.clear();
        } else if change.actor != self.actor {
            // Equal final content is not proof that nobody touched the cell: a peer may have
            // written it and written the actor's value back. Remember the touch in every step
            // that holds the cell.
            self.history.mark_touched(&applied.changed);
        }
        Ok(applied)
    }

    /// Catch up after a reconnect: apply the ordered sets the room kept, in order.
    ///
    /// A set at or below the held version is a replay and changes nothing; the first gap stops the
    /// catch-up with [`ApplyError::VersionGap`], so the client never fills a hole by guessing. The
    /// local history survives, because this is the same replica, not a fresh join — a structural
    /// tail still clears it under the rules of [`Replica::apply_remote`].
    pub fn reconnect(&mut self, tail: &[ChangeSet]) -> Result<Vec<Applied>, ApplyError> {
        let mut applied = Vec::with_capacity(tail.len());
        for change in tail {
            applied.push(self.apply_remote(change)?);
        }
        Ok(applied)
    }

    /// Installs a compacted room snapshot. A snapshot is the whole document at a version, so it
    /// replaces the replica's state and history instead of moving one version at a time; a client
    /// that resumes below the relay's journal base can only catch up this way. A snapshot at or
    /// below the held version changes nothing, so a replayed snapshot is a duplicate.
    pub fn apply_snapshot(&mut self, snapshot: Snapshot) -> Result<Applied, ApplyError> {
        let image = snapshot.image;
        if image.version <= self.doc.version() {
            return Ok(Applied { version: self.doc.version(), changed: Vec::new(), structural: false, duplicate: true });
        }
        let mut restored = image.workbook.clone();
        // Kept file content and file ids stay local, exactly as a structural image restore.
        keep_local_provenance(&mut restored, &image.keys, &self.doc.wb, &self.doc.keys);
        restore_kept_parts(&mut restored, &image.keys, &image.kept);
        restore_kept_anchors(&mut restored, &image.keys, &image.kept)?;
        recalc_all(&mut self.doc.calc, &mut restored, None);
        self.doc.wb = restored;
        self.doc.keys = image.keys;
        self.doc.version = image.version;
        // A jump this far invalidates every recorded step, so local history starts over.
        self.history.clear();
        Ok(Applied { version: image.version, changed: Vec::new(), structural: true, duplicate: false })
    }

    /// Applies one relay entry: the entry's [`Sequence`] is the set's version, so a replayed entry
    /// at or below the held version is a duplicate and changes nothing, and the version only
    /// moves when the relay recorded a new position. A sequence beyond the next position is a
    /// gap: nothing is applied after it, and the caller replays the missing tail or reloads a
    /// [`Commit`] snapshot. An entry whose bytes are a [`Snapshot`] is installed wholesale first,
    /// so a client below the relay's journal base catches up in one step.
    pub fn apply_entry(&mut self, entry: &Entry) -> Result<Applied, EntryError> {
        let payload = match &entry.body {
            Body::Frame(frame) => Some(frame.bytes()),
            Body::Command { scope, payload } if scope.as_str() == CHANGE_SCOPE => Some(payload.as_slice()),
            _ => None,
        };
        if let Some(bytes) = payload
            && let Some(snapshot) = Snapshot::decode(bytes)
        {
            return Ok(self.apply_snapshot(snapshot)?);
        }
        let change = ChangeSet::from_entry(entry)?;
        Ok(self.apply_remote(&change)?)
    }

    /// Applies the relay's ordered tail, oldest first, with the same replay and gap rules.
    pub fn apply_entries(&mut self, entries: &[Entry]) -> Result<Vec<Applied>, EntryError> {
        let mut applied = Vec::with_capacity(entries.len());
        for entry in entries {
            applied.push(self.apply_entry(entry)?);
        }
        Ok(applied)
    }

    /// Undoes this actor's last step as a new ordered change set. A cell step is refused when a
    /// peer has written one of its cells since; a structural step is refused unless the document
    /// still equals the image the step produced, so an undo never silently drops someone else's
    /// edit.
    pub fn undo(&mut self) -> Result<ChangeSet, EditError> {
        let actor = self.actor.clone();
        self.undo_as(&actor)
    }

    /// Undoes `actor`'s last step. Only that user's stack moves; another user's recorded step is
    /// untouched, which is what per-user history means in a session that shares one document.
    pub fn undo_as(&mut self, actor: &str) -> Result<ChangeSet, EditError> {
        if !self.role.can_write() {
            return Err(EditError::Viewer);
        }
        let Some(mut step) = self.history.user(actor).undo.pop() else {
            return Err(EditError::NothingToUndo);
        };
        let ops = match self.inverse(&step, true) {
            Ok(ops) => ops,
            Err(error) => {
                self.history.user(actor).undo.push(step);
                return Err(error);
            }
        };
        let version = self.doc.version().saturating_add(1);
        let recalc = Recalc::fresh(actor);
        match self.doc.apply_ops(version, &ops, Some(&recalc)) {
            Ok(_) => {
                if let Step::Cells(states) = &mut step {
                    // The restore is now the newest write of these cells; an older peer touch no
                    // longer says anything about the state redo would return to.
                    for state in states {
                        state.peer_touched = false;
                    }
                }
                self.history.user(actor).redo.push(step);
                Ok(ChangeSet { version, actor: actor.to_owned(), origin: Origin::Undo, ops, recalc: Some(recalc) })
            }
            Err(error) => {
                self.history.user(actor).undo.push(step);
                Err(EditError::Apply(error))
            }
        }
    }

    /// Puts the last undone step back as a new ordered change set, under the same rules.
    pub fn redo(&mut self) -> Result<ChangeSet, EditError> {
        let actor = self.actor.clone();
        self.redo_as(&actor)
    }

    /// Redoes `actor`'s last undone step, leaving every other user's history alone.
    pub fn redo_as(&mut self, actor: &str) -> Result<ChangeSet, EditError> {
        if !self.role.can_write() {
            return Err(EditError::Viewer);
        }
        let Some(mut step) = self.history.user(actor).redo.pop() else {
            return Err(EditError::NothingToRedo);
        };
        let ops = match self.inverse(&step, false) {
            Ok(ops) => ops,
            Err(error) => {
                self.history.user(actor).redo.push(step);
                return Err(error);
            }
        };
        let version = self.doc.version().saturating_add(1);
        let recalc = Recalc::fresh(actor);
        match self.doc.apply_ops(version, &ops, Some(&recalc)) {
            Ok(_) => {
                if let Step::Cells(states) = &mut step {
                    for state in states {
                        state.peer_touched = false;
                    }
                }
                self.history.user(actor).undo.push(step);
                Ok(ChangeSet { version, actor: actor.to_owned(), origin: Origin::Redo, ops, recalc: Some(recalc) })
            }
            Err(error) => {
                self.history.user(actor).redo.push(step);
                Err(EditError::Apply(error))
            }
        }
    }

    /// The operations that take the document from one side of `step` to the other: `undo` targets
    /// the recorded `before` state, redo the `after` one.
    fn inverse(&self, step: &Step, undo: bool) -> Result<Vec<Op>, EditError> {
        match step {
            Step::Cells(states) => {
                let mut ops = Vec::with_capacity(states.len());
                for state in states {
                    let current = normalize(self.doc.cell(state.sheet, state.at).cloned());
                    let (expected, target) = if undo { (&state.after, &state.before) } else { (&state.before, &state.after) };
                    if state.peer_touched || !same_content(&current, expected) {
                        return Err(EditError::CellChanged { sheet: state.sheet, at: state.at });
                    }
                    ops.push(Op::RestoreCell {
                        sheet: state.sheet,
                        at: state.at,
                        cell: target.clone(),
                        picture: if undo { state.before_picture.clone() } else { None },
                    });
                }
                Ok(ops)
            }
            Step::Structure { before, after } => {
                // The image now carries each sheet's kept drawing parts themselves, so a line edit
                // on a sheet with kept form controls or embedded objects undoes like any other
                // structural edit: restoring the `before` image recreates the drawing at its
                // pre-edit anchors on every receiver, including one that joined without a copy.
                let (expected, target) = if undo { (after, before) } else { (before, after) };
                if !same_image(&self.doc.image(), expected) {
                    return Err(EditError::StructureChanged);
                }
                Ok(vec![Op::RestoreStructure { image: Box::new(target.as_ref().clone()) }])
            }
        }
    }

    fn capture(&self, ops: &[Op]) -> Vec<CellSnapshot> {
        // One snapshot per addressed cell, in first-occurrence order. The membership test is a
        // set: a paste or a room seed can carry a hundred thousand cells in one set, and the
        // linear scan this replaces was quadratic in that count.
        let mut seen = BTreeSet::new();
        let mut out: Vec<CellSnapshot> = Vec::new();
        for op in ops {
            if let Op::Cell { sheet, at, .. } = op
                && seen.insert((*sheet, *at))
            {
                out.push(CellSnapshot {
                    sheet: *sheet,
                    at: *at,
                    cell: normalize(self.doc.cell(*sheet, *at).cloned()),
                    picture: self.doc.picture(*sheet, *at),
                });
            }
        }
        out
    }
}

fn is_reserved(op: &Op) -> bool {
    matches!(op, Op::RestoreCell { .. } | Op::RestoreStructure { .. })
}

fn normalize(cell: Option<Cell>) -> Option<Cell> {
    cell.map(normalize_cell)
}

fn normalize_cell(mut cell: Cell) -> Cell {
    if let Some(formula) = cell.formula.take() {
        let plain = (*formula).clone().without_cached_tree();
        cell.formula = Some(Arc::new(plain));
    }
    cell
}

/// Whether two snapshots hold the same content, not just the same cached result.
///
/// A formula's or a Python cell's `value` is a cache: a peer's edit to a precedent recalculates it
/// without touching the cell, so comparing values would refuse an undo nobody conflicted with.
fn same_content(current: &Option<Cell>, recorded: &Option<Cell>) -> bool {
    match (current, recorded) {
        (None, None) => true,
        (Some(current), Some(recorded)) => comparable(current) == comparable(recorded),
        _ => false,
    }
}

fn comparable(cell: &Cell) -> Cell {
    let mut cell = normalize_cell(cell.clone());
    if cell.formula.is_some() || cell.py.is_some() {
        cell.value = Value::Empty;
    }
    cell
}

fn sheet_index(keys: &[SheetKey], key: SheetKey) -> Result<usize, ApplyError> {
    keys.iter().position(|known| *known == key).ok_or(ApplyError::UnknownSheet(key))
}

/// Recalculates the whole workbook and keeps the graph it built for the next set.
///
/// A structural set moved the formulas themselves (a row insert shifts every reference, a sheet
/// add changes the indices), so the graph is rebuilt from the workbook; so does a snapshot, a
/// block of text, and the first set of a document that arrived without a calculation.
fn recalc_all(calc: &mut Option<Calc>, wb: &mut Workbook, stamp: Option<&Recalc>) {
    let mut fresh = Calc::default();
    // The collaboration document keeps a volatile formula's cached value (and spill) through a
    // wholesale pass: that value travelled in the ordered set, so a snapshot, a commit or a
    // structural rebuild must not draw a new clock or random number and diverge from it.
    fresh.preserve_volatile = true;
    if let Some(stamp) = stamp {
        fresh.seed_recalc(stamp.seed, stamp.now);
    }
    fresh.recalc_all(wb);
    fresh.end_recalc();
    *calc = Some(fresh);
}

/// Recalculates what a content set wrote: its cells and everything that reads them, through the
/// graph kept beside the document.
///
/// `changed` is in sheet-index space, the graph's keys. With no graph yet the workbook was never
/// calculated here, so this is the one full pass (`recalc_all`); every later content set is
/// proportional to the set and its dependents, not to the workbook.
fn recalc_changed(calc: &mut Option<Calc>, wb: &mut Workbook, changed: &[Key]) {
    if changed.is_empty() {
        return;
    }
    if calc.is_none() {
        recalc_all(calc, wb, None);
    } else if let Some(built) = calc.as_mut() {
        built.cells_changed(wb, changed);
    }
}

fn validate_range(range: RangeRef) -> Result<(), ApplyError> {
    // `RangeRef` deserialisation does not order its endpoints, and `count`/`iter_range` subtract
    // rows and columns without checking, so a reversed pair would underflow before any bound test.
    let ordered = range.start.row <= range.end.row && range.start.col <= range.end.col;
    if ordered && range.start.is_valid() && range.end.is_valid() { Ok(()) } else { Err(ApplyError::InvalidRange(range)) }
}

/// What the formula bar shows for a cell: the formula text with its `=`, the value display
/// otherwise. A cell with neither is the empty string.
fn input_of(cell: &Cell) -> String {
    match &cell.formula {
        Some(formula) => format!("={}", formula.text),
        None => cell.value.display(),
    }
}

fn write_cell(wb: &mut Workbook, key: SheetKey, index: usize, at: CellRef, input: &CellInput) -> Result<(), ApplyError> {
    if !at.is_valid() {
        return Err(ApplyError::InvalidCell(at));
    }
    let system = wb.date_system;
    let sheet = wb.sheet_mut(index).ok_or(ApplyError::UnknownSheet(key))?;
    let style = sheet.style_id(at);
    match input {
        CellInput::Blank => {
            if let Some(mut cell) = sheet.cells.get(at).cloned() {
                cell.clear_content();
                sheet.set_cell(at, cell);
            } else {
                let _ = sheet.remove_cell(at);
            }
        }
        CellInput::Auto(text) => {
            if text.starts_with('=') {
                let formula = Formula::new(text);
                sheet.set_cell(at, Cell { value: Value::Empty, formula: Some(Arc::new(formula)), style, py: None });
            } else {
                let parsed = parse_input(text, system);
                sheet.set_cell(at, Cell { value: parsed.value, formula: None, style, py: None });
            }
        }
    }
    Ok(())
}

fn restore_cell(
    wb: &mut Workbook,
    key: SheetKey,
    index: usize,
    at: CellRef,
    cell: &Option<Cell>,
    picture: &Option<Arc<CellPicture>>,
) -> Result<(), ApplyError> {
    if !at.is_valid() {
        return Err(ApplyError::InvalidCell(at));
    }
    let sheet = wb.sheet_mut(index).ok_or(ApplyError::UnknownSheet(key))?;
    match cell {
        Some(cell) => sheet.set_cell(at, cell.clone()),
        None => {
            let _ = sheet.remove_cell(at);
        }
    }
    if let Some(picture) = picture {
        sheet.set_picture(at, Arc::clone(picture));
    }
    Ok(())
}

fn merge(wb: &mut Workbook, key: SheetKey, index: usize, range: RangeRef) -> Result<Vec<CellRef>, ApplyError> {
    validate_range(range)?;
    if range.is_single() {
        return Err(ApplyError::SingleCellMerge);
    }
    if range.count() > MERGE_CELL_LIMIT {
        return Err(ApplyError::MergeTooLarge);
    }
    let sheet = wb.sheet_mut(index).ok_or(ApplyError::UnknownSheet(key))?;
    sheet.clear_spill(range);
    sheet.merges.retain(|merge| !merge.intersects(&range));
    sheet.merges.push(range);
    let cleared: Vec<CellRef> = sheet.cells.iter_range(range).map(|(at, _)| at).filter(|at| *at != range.start).collect();
    for at in &cleared {
        if let Some(mut cell) = sheet.cells.get(*at).cloned() {
            cell.clear_content();
            sheet.set_cell(*at, cell);
        }
    }
    Ok(cleared)
}

fn unmerge(wb: &mut Workbook, key: SheetKey, index: usize, range: RangeRef) -> Result<(), ApplyError> {
    validate_range(range)?;
    let sheet = wb.sheet_mut(index).ok_or(ApplyError::UnknownSheet(key))?;
    sheet.merges.retain(|merge| !merge.intersects(&range));
    Ok(())
}

fn rename_sheet(wb: &mut Workbook, key: SheetKey, index: usize, name: &str) -> Result<(), ApplyError> {
    if wb.protected_structure {
        return Err(ApplyError::ProtectedStructure);
    }
    let old = wb.sheet(index).ok_or(ApplyError::UnknownSheet(key))?.name.clone();
    let name = name.trim();
    if name.is_empty() {
        return Err(ApplyError::BlankSheetName);
    }
    if old == name {
        return Ok(());
    }
    wb.check_sheet_name(name, Some(index)).map_err(|why| ApplyError::SheetName { name: name.to_string(), why })?;
    let sheet = wb.sheet_mut(index).ok_or(ApplyError::UnknownSheet(key))?;
    sheet.name = name.to_string();
    for sheet_index in 0..wb.sheets.len() {
        let formulas: Vec<(CellRef, Arc<Formula>)> = wb
            .sheet(sheet_index)
            .map(|sheet| sheet.cells.iter().filter_map(|(at, cell)| cell.formula.clone().map(|formula| (at, formula))).collect())
            .unwrap_or_default();
        let Some(sheet) = wb.sheet_mut(sheet_index) else { continue };
        for (at, formula) in formulas {
            let Some(expr) = formula.expr() else { continue };
            let renamed = adjust::rename_sheet(expr, &old, name);
            if gridcraft_formula::print(&renamed) == formula.text.as_str() {
                continue;
            }
            let mut next = Formula::from_expr(renamed);
            next.array = formula.array;
            next.dynamic = formula.dynamic;
            if let Some(cell) = sheet.cells.get_mut(at) {
                cell.formula = Some(Arc::new(next));
            }
        }
    }
    // A PivotChart keeps its `Sheet!PivotTable` link to this report; the link follows the rename
    // the way the app's Rename Sheet rewrites it.
    for sheet_index in 0..wb.sheets.len() {
        let Some(sheet) = wb.sheet_mut(sheet_index) else { continue };
        for chart in sheet.charts.iter_mut() {
            if let Some(link) = chart.pivot.as_deref() {
                chart.pivot = Some(retarget_pivot_link(link, &old, name));
            }
        }
    }
    // Chart series, a control's linked cell and a Python `xl("…")` literal name the sheet too.
    wb.rewrite_cell_links(|_, expr| adjust::rename_sheet(expr, &old, name));
    wb.rewrite_python_refs(&|_, expr| adjust::rename_sheet(expr, &old, name)).map_err(|error| ApplyError::Unsupported(error.to_string()))?;
    let mut names = wb.names_mut();
    for defined in names.iter_mut() {
        if let Ok(expr) = gridcraft_formula::parse_name(&defined.formula) {
            defined.formula = gridcraft_formula::print(&adjust::rename_sheet(expr, &old, name));
        }
    }
    Ok(())
}

fn add_sheet(wb: &mut Workbook, keys: &mut Vec<SheetKey>, key: SheetKey, name: &str) -> Result<(), ApplyError> {
    if wb.protected_structure {
        return Err(ApplyError::ProtectedStructure);
    }
    if keys.contains(&key) {
        return Err(ApplyError::SheetKeyInUse(key));
    }
    let name = name.trim();
    if name.is_empty() {
        return Err(ApplyError::BlankSheetName);
    }
    wb.check_sheet_name(name, None).map_err(|why| ApplyError::SheetName { name: name.to_string(), why })?;
    wb.sheets.push(Arc::new(Sheet::new(name)));
    keys.push(key);
    Ok(())
}

fn insert_lines(
    wb: &mut Workbook,
    keys: &[SheetKey],
    key: SheetKey,
    axis: Axis,
    at: u32,
    count: u32,
    within: Option<&[Vec<CellRef>]>,
) -> Result<(), ApplyError> {
    if wb.protected_structure {
        return Err(ApplyError::ProtectedStructure);
    }
    if count == 0 {
        return Err(ApplyError::EmptyLines);
    }
    let limit = axis.limit();
    if at >= limit {
        return Err(ApplyError::InvalidLine(at));
    }
    if at.checked_add(count).is_none_or(|end| end > limit) {
        return Err(ApplyError::LinesPastEnd { at, count });
    }
    let index = sheet_index(keys, key)?;
    let name = wb.sheet(index).ok_or(ApplyError::UnknownSheet(key))?.name.clone();
    let kept = gridcraft_xlsx::snapshot_kept_drawings(wb.sheet(index).ok_or(ApplyError::UnknownSheet(key))?)
        .map_err(|error| ApplyError::Unsupported(error.to_string()))?;
    let sheet = wb.sheet_mut(index).ok_or(ApplyError::UnknownSheet(key))?;
    match axis {
        Axis::Rows => sheet.cells.shift_rows(at, i64::from(count)),
        Axis::Cols => sheet.cells.shift_cols(at, i64::from(count)),
    }
    sheet.insert_lines(axis.adjust(), at, count);
    gridcraft_xlsx::shift_kept_drawings(sheet, kept, axis.adjust(), at, count, true).map_err(|error| ApplyError::Unsupported(error.to_string()))?;
    rewrite_attached(wb, &name, &adjust::Edit::Insert { axis: axis.adjust(), at, count }, within)
}

fn delete_lines(
    wb: &mut Workbook,
    keys: &[SheetKey],
    key: SheetKey,
    axis: Axis,
    at: u32,
    count: u32,
    within: Option<&[Vec<CellRef>]>,
) -> Result<(), ApplyError> {
    if wb.protected_structure {
        return Err(ApplyError::ProtectedStructure);
    }
    if count == 0 {
        return Err(ApplyError::EmptyLines);
    }
    let limit = axis.limit();
    if at >= limit {
        return Err(ApplyError::InvalidLine(at));
    }
    // Deleting past the last line only removes up to the end of the sheet, as in the app.
    let count = count.min(limit - at);
    let index = sheet_index(keys, key)?;
    let name = wb.sheet(index).ok_or(ApplyError::UnknownSheet(key))?.name.clone();
    let kept = gridcraft_xlsx::snapshot_kept_drawings(wb.sheet(index).ok_or(ApplyError::UnknownSheet(key))?)
        .map_err(|error| ApplyError::Unsupported(error.to_string()))?;
    let sheet = wb.sheet_mut(index).ok_or(ApplyError::UnknownSheet(key))?;
    let block = match axis {
        Axis::Rows => RangeRef::rows(at, at.saturating_add(count - 1)),
        Axis::Cols => RangeRef::cols(at, at.saturating_add(count - 1)),
    };
    sheet.take_cells(block);
    match axis {
        Axis::Rows => sheet.cells.shift_rows(at.saturating_add(count), -i64::from(count)),
        Axis::Cols => sheet.cells.shift_cols(at.saturating_add(count), -i64::from(count)),
    }
    sheet.shift_features(axis.adjust(), at, count, false);
    gridcraft_xlsx::shift_kept_drawings(sheet, kept, axis.adjust(), at, count, false).map_err(|error| ApplyError::Unsupported(error.to_string()))?;
    rewrite_attached(wb, &name, &adjust::Edit::Delete { axis: axis.adjust(), at, count }, within)
}

fn delete_sheet(wb: &mut Workbook, keys: &mut Vec<SheetKey>, key: SheetKey) -> Result<(), ApplyError> {
    if wb.protected_structure {
        return Err(ApplyError::ProtectedStructure);
    }
    let index = sheet_index(keys, key)?;
    let name = wb.sheet(index).ok_or(ApplyError::UnknownSheet(key))?.name.clone();
    let order: Vec<String> = wb.sheets.iter().map(|sheet| sheet.name.clone()).collect();
    let visible = wb.sheets.iter().filter(|sheet| sheet.visibility == Visibility::Visible).count();
    if visible <= 1 && wb.sheet(index).is_some_and(|sheet| sheet.visibility == Visibility::Visible) {
        return Err(ApplyError::LastSheet);
    }
    wb.sheets.remove(index);
    keys.remove(index);
    for si in 0..wb.sheets.len() {
        let formulas: Vec<(CellRef, Arc<Formula>)> = wb
            .sheet(si)
            .map(|sheet| sheet.cells.iter().filter_map(|(at, cell)| cell.formula.clone().map(|formula| (at, formula))).collect())
            .unwrap_or_default();
        let Some(sheet) = wb.sheet_mut(si) else { continue };
        for (at, formula) in formulas {
            let Some(expr) = formula.expr() else { continue };
            let adjusted = adjust::delete_sheet(expr, &name, &order);
            if gridcraft_formula::print(&adjusted) == formula.text.as_str() {
                continue;
            }
            let mut next = Formula::from_expr(adjusted);
            next.array = formula.array;
            next.dynamic = formula.dynamic;
            if let Some(cell) = sheet.cells.get_mut(at) {
                cell.formula = Some(Arc::new(next));
            }
        }
    }
    // Chart series, a control's linked cell and a Python `xl("…")` literal that named the deleted
    // sheet become `#REF!`/`#BLOCKED!`, as they do through the app's own Delete Sheet.
    wb.rewrite_python_refs(&|_, expr| adjust::delete_sheet(expr, &name, &order)).map_err(|error| ApplyError::Unsupported(error.to_string()))?;
    wb.rewrite_cell_links(|_, expr| adjust::delete_sheet(expr, &name, &order));
    let mut names = wb.names_mut();
    names.retain(|defined| defined.scope != Some(index));
    for defined in names.iter_mut() {
        if let Some(scope) = defined.scope.as_mut()
            && *scope > index
        {
            *scope -= 1;
        }
        if let Ok(expr) = gridcraft_formula::parse_name(&defined.formula) {
            defined.formula = gridcraft_formula::print(&adjust::delete_sheet(expr, &name, &order));
        }
    }
    drop(names);
    if wb.active_sheet() >= wb.sheets.len() || wb.active_sheet() > index {
        wb.set_active_sheet(wb.active_sheet().saturating_sub(1).min(wb.sheets.len().saturating_sub(1)));
    }
    Ok(())
}

fn move_sheet(wb: &mut Workbook, keys: &mut Vec<SheetKey>, key: SheetKey, to: u32) -> Result<(), ApplyError> {
    if wb.protected_structure {
        return Err(ApplyError::ProtectedStructure);
    }
    let index = sheet_index(keys, key)?;
    let len = wb.sheets.len();
    if len == 0 {
        return Err(ApplyError::UnknownSheet(key));
    }
    let at = (to as usize).min(len - 1);
    if at == index {
        return Ok(());
    }
    let sheet = wb.sheets.remove(index);
    keys.remove(index);
    wb.sheets.insert(at, sheet);
    keys.insert(at, key);
    // Names scoped to a sheet follow it, as the app's Move Sheet does.
    for defined in wb.names_mut().iter_mut() {
        if let Some(scope) = defined.scope.as_mut() {
            *scope = match *scope {
                x if x == index => at,
                x if index < x && x <= at => x - 1,
                x if at <= x && x < index => x + 1,
                x => x,
            };
        }
    }
    wb.set_active_sheet(at);
    Ok(())
}

/// Whether two structural images depict the same document. The recorded [`DocumentImage::version`]
/// is lineage metadata, not content: a step's `after` image still describes the document after
/// later cell sets moved the version on, so undo compares the workbook and the key order only. The
/// kept drawing parts are skipped in the workbook's JSON and carried in [`DocumentImage::kept`];
/// its anchors are derived from the sheet's line sizes, which a later cell set can change without
/// moving a drawing, so they are not part of the comparison.
fn same_image(current: &DocumentImage, recorded: &DocumentImage) -> bool {
    current.workbook == recorded.workbook && current.keys == recorded.keys
}

/// Copies the receiver's local read of the file — the runtime sheet identity, the `sheetId` and
/// the unmodelled parts kept for saving — into a structural image that does not carry those fields
/// (the image's workbook is JSON and they are skipped). Matched by [`SheetKey`], so a sheet the
/// image does not have is simply not restored, and a sheet it has keeps the parts this replica read
/// except where the image carried its kept drawing ([`restore_kept_parts`] replaces those).
fn keep_local_provenance(restored: &mut Workbook, restored_keys: &[SheetKey], local: &Workbook, local_keys: &[SheetKey]) {
    for (index, key) in restored_keys.iter().enumerate() {
        let Some(local_sheet) = local_keys.iter().position(|known| known == key).and_then(|local_index| local.sheets.get(local_index)) else {
            continue;
        };
        let Some(shared) = restored.sheets.get_mut(index) else { continue };
        let sheet = Arc::make_mut(shared);
        sheet.uid = local_sheet.uid;
        sheet.file_id = local_sheet.file_id;
        sheet.preserved = local_sheet.preserved.clone();
    }
}

/// Installs each sheet's kept drawing parts the image carried, replacing the drawing content this
/// replica read ([`keep_local_provenance`] put it there). A replica that held no copy gains the
/// drawing; a sheet's other unmodelled parts (pivots, printer settings) stay untouched. The image's
/// bytes already sit at the recorded anchors.
fn restore_kept_parts(restored: &mut Workbook, keys: &[SheetKey], kept: &[SheetKeptDrawings]) {
    for sheet_kept in kept {
        let Some(index) = keys.iter().position(|known| *known == sheet_kept.key) else { continue };
        let Some(shared) = restored.sheets.get_mut(index) else { continue };
        let sheet = Arc::make_mut(shared);
        gridcraft_xlsx::restore_kept_parts(sheet, &sheet_kept.parts);
    }
}

/// Moves any kept drawing anchors that stayed local to the positions the image recorded. A replica
/// that already installed the image's parts needs nothing here (they sit at those anchors); an
/// image without drawing bytes still moves the parts this replica holds. A part the receiver does
/// not hold is skipped rather than created. A malformed local drawing refuses the image with
/// [`ApplyError::Unsupported`], as a line edit refuses the same malformed anchor.
fn restore_kept_anchors(restored: &mut Workbook, keys: &[SheetKey], kept: &[SheetKeptDrawings]) -> Result<(), ApplyError> {
    for sheet_kept in kept {
        // An image that carried the drawing bytes already installed them at the recorded anchors.
        if !sheet_kept.parts.is_empty() {
            continue;
        }
        let Some(index) = keys.iter().position(|known| *known == sheet_kept.key) else { continue };
        let Some(shared) = restored.sheets.get_mut(index) else { continue };
        let sheet = Arc::make_mut(shared);
        gridcraft_xlsx::restore_kept_drawings(sheet, &sheet_kept.drawings).map_err(|error| ApplyError::Unsupported(error.to_string()))?;
    }
    Ok(())
}

/// Rewrites the references a line edit moves: every formula, name, chart series, control link,
/// sparkline and PivotTable source and Python `xl("…")` literal through [`Workbook::rewrite_refs`].
/// A Python rewrite that would not fit one cell refuses the whole set with
/// [`ApplyError::Unsupported`]; `apply_ops` works on a copy, so the document is left as it was.
///
/// With `within` (a line set under a calculated document) only the cell formulas the graph names
/// are transformed ([`Workbook::rewrite_refs_visiting`]); the other holders are always visited.
fn rewrite_attached(wb: &mut Workbook, target: &str, edit: &adjust::Edit, within: Option<&[Vec<CellRef>]>) -> Result<(), ApplyError> {
    match within {
        Some(cells) => wb.rewrite_refs_visiting(target, edit, cells),
        None => wb.rewrite_refs(target, edit),
    }
    .map_err(|error| ApplyError::Unsupported(error.to_string()))
}

/// The formulas a line edit on sheet `index` can change, one list per sheet: the graph's answer
/// (what reads that sheet at or past `at`, plus every dynamic formula), with the keys on the
/// edited sheet carried to where the edit moves the cells. Deleted lines drop their formulas.
///
/// A formula whose references all resolve before `at` keeps its text — its own cell moves, nothing
/// it reads does — so it is not in the list, and [`Workbook::rewrite_refs_visiting`] does not read
/// it. Same edit, same result, without parsing every formula in the document.
///
/// The list is the whole answer even when the line moves most of the formulas: a moved formula's
/// text is a function of its tree, and the tree only changes when a reference it holds crosses the
/// line, which is exactly what the graph names. The rewrite therefore does not fall back to the
/// wholesale walk for a line over most of the sheet; it adjusts the reached formulas and prints
/// none of them (the model renders the text on first read).
///
/// [`Calc::line_rewrite_plan`] holds the answer, so the app's own line commands and this adapter
/// narrow through one implementation.
fn line_rewrite_plan(calc: &Calc, wb: &Workbook, index: usize, axis: adjust::Axis, at: u32, count: u32, insert: bool) -> Vec<Vec<CellRef>> {
    calc.line_rewrite_plan(wb, index, axis, &[gridcraft_calc::LineEdit { at, count, insert }])
}

/// Retargets a PivotChart's `Sheet!PivotTable` link when it names `old`. A link that names another
/// sheet, or carries an external `[Book.xlsx]` prefix, keeps its text.
fn retarget_pivot_link(link: &str, old: &str, new: &str) -> String {
    let Some((sheet, pivot)) = link.rsplit_once('!') else { return link.to_string() };
    let sheet = gridcraft_core::unquote_sheet(sheet.trim());
    if !sheet.eq_ignore_ascii_case(old) {
        return link.to_string();
    }
    format!("{}!{}", gridcraft_formula::quote_sheet(new), pivot.trim())
}

/// The ordered change set that turns `from` into `to` under the replica's sheet keys.
///
/// Shared by the native shell's room and the browser room: the feed path is one function, so
/// the two clients cannot drift on what a cell write, style, merge or sheet change travels as.
///
/// Sheet operations come first (the cell operations address the keys after a rename, add, delete
/// or move), then merges, then cells: a content write, a Python code change, a style change and a
/// picture change per address. A cell the wire cannot carry faithfully is skipped rather than
/// retyped: error/array caches and a text value that the formula bar would parse as a number.
pub fn ops_between(from: &Workbook, from_keys: &[SheetKey], mut next_key: u64, to: &Workbook) -> Vec<Op> {
    let mut ops = Vec::new();
    let mut mapping: Vec<(String, SheetKey)> = from.sheets.iter().zip(from_keys).map(|(sheet, key)| (sheet.name.clone(), *key)).collect();
    let now_names: Vec<&str> = to.sheets.iter().map(|sheet| sheet.name.as_str()).collect();

    // A rename keeps the sheet's key, so its cells and history stay attached; only a workbook
    // with the same sheet count can tell a rename from an add plus a delete.
    if from.sheets.len() == to.sheets.len() {
        for index in 0..to.sheets.len() {
            let now_name = &to.sheets[index].name;
            let Some((name, key)) = mapping.get(index).map(|(name, key)| (name.clone(), *key)) else {
                continue;
            };
            // A name that still exists elsewhere in either workbook is a move, not a rename; a
            // real rename has left the old name and taken a name nothing else holds.
            if name == *now_name || now_names.contains(&name.as_str()) || mapping.iter().any(|(known, _)| known == now_name) {
                continue;
            }
            ops.push(Op::RenameSheet { sheet: key, name: now_name.clone() });
            if let Some((name, _)) = mapping.get_mut(index) {
                *name = now_name.clone();
            }
        }
    }

    // Deleted sheets leave their keys behind; added ones get the next free key.
    let mut kept: Vec<(String, SheetKey)> = Vec::with_capacity(mapping.len());
    for (name, key) in mapping {
        if now_names.contains(&name.as_str()) {
            kept.push((name, key));
        } else {
            ops.push(Op::DeleteSheet { sheet: key });
        }
    }
    let mut mapping = kept;
    for name in &now_names {
        if !mapping.iter().any(|(known, _)| known == name) {
            let key = SheetKey(next_key);
            next_key = next_key.saturating_add(1);
            ops.push(Op::AddSheet { key, name: (*name).to_owned() });
            mapping.push(((*name).to_owned(), key));
        }
    }
    // Sheet order follows the target, one move at a time.
    for (index, name) in now_names.iter().enumerate() {
        if mapping.get(index).is_some_and(|(known, _)| known == name) {
            continue;
        }
        if let Some(position) = mapping.iter().position(|(known, _)| known == name) {
            let entry = mapping.remove(position);
            ops.push(Op::MoveSheet { sheet: entry.1, to: index as u32 });
            mapping.insert(index, entry);
        }
    }

    // Per sheet, matched by name: a renamed sheet still compares against its own content.
    let system = to.date_system;
    for sheet in &to.sheets {
        let Some(key) = mapping.iter().find(|(name, _)| name == &sheet.name).map(|(_, key)| *key) else {
            continue;
        };
        let base = from.sheets.iter().find(|known| known.name == sheet.name);

        // Merges first: a merge clears the cells it covers, so the content ops that follow see
        // the sheet as it ends up.
        let before_merges = base.map(|base| base.merges.clone()).unwrap_or_default();
        for range in &before_merges {
            if !sheet.merges.contains(range) {
                ops.push(Op::Unmerge { sheet: key, range: *range });
            }
        }
        for range in &sheet.merges {
            if !before_merges.contains(range) {
                ops.push(Op::Merge { sheet: key, range: *range });
            }
        }

        let mut at: BTreeSet<CellRef> = sheet.cells.iter().map(|(at, _)| at).collect();
        if let Some(base) = base {
            at.extend(base.cells.iter().map(|(at, _)| at));
        }
        for cell_at in at {
            let before = base.and_then(|base| base.cells.get(cell_at));
            let after = sheet.cells.get(cell_at);

            // Python is carried by its code (and kept result), not by input text: compare it
            // separately and let the content op handle a transition to or from a Python cell.
            let before_py = before.and_then(|cell| cell.py.as_deref());
            let after_py = after.and_then(|cell| cell.py.as_deref());
            if before_py != after_py {
                ops.push(Op::SetPython { sheet: key, at: cell_at, py: after_py.cloned() });
            }
            match (before_py, after_py) {
                (None, None) => {
                    if !same_wire_content(before, after) {
                        push_content(&mut ops, key, cell_at, after, system);
                    }
                }
                // Both Python cells: the code op above carries the change.
                (Some(_), Some(_)) => {}
                // A transition needs the non-Python side's content as well.
                _ => push_content(&mut ops, key, cell_at, after, system),
            }

            // Formatting travels as a style value, interned by the receiver; only a resolved
            // difference is sent, so two style tables that number the same format differently
            // do not produce a change.
            let before_style = before.map(|cell| cell.style);
            let after_style = after.map(|cell| cell.style);
            let changed = match (before_style, after_style) {
                (Some(before), Some(after)) => from.styles.get(before) != to.styles.get(after),
                (Some(before), None) => *from.styles.get(before) != Style::default(),
                (None, Some(after)) => *to.styles.get(after) != Style::default(),
                (None, None) => false,
            };
            if changed {
                let style = after_style.map(|id| to.styles.get(id).clone()).filter(|style| style != &Style::default());
                ops.push(Op::SetStyle { sheet: key, at: cell_at, style });
            }
        }

        // Pictures last: a cell write removes the picture at an address, so the picture op
        // re-adds one the target still holds.
        let mut pictures: BTreeSet<CellRef> = sheet.cell_pictures.keys().copied().collect();
        if let Some(base) = base {
            pictures.extend(base.cell_pictures.keys().copied());
        }
        for at in pictures {
            let before = base.and_then(|base| base.cell_pictures.get(&at));
            let after = sheet.cell_pictures.get(&at);
            if before != after {
                ops.push(Op::SetPicture { sheet: key, at, picture: after.cloned() });
            }
        }
    }
    ops
}

/// One cell's content op, or none when the wire cannot carry it faithfully.
fn push_content(ops: &mut Vec<Op>, sheet: SheetKey, at: CellRef, after: Option<&Cell>, system: DateSystem) {
    match after {
        Some(cell) => {
            if let Some(input) = wire_input(cell, system) {
                ops.push(Op::Cell { sheet, at, input });
            }
        }
        None => ops.push(Op::Cell { sheet, at, input: CellInput::Blank }),
    }
}

/// Whether two cells carry the same wire content. Python cells are not compared: they do not
/// travel in this increment.
fn same_wire_content(before: Option<&Cell>, after: Option<&Cell>) -> bool {
    match (before, after) {
        (Some(before), Some(after)) if before.py.is_some() || after.py.is_some() => true,
        (Some(before), Some(after)) => before.input_text() == after.input_text(),
        (None, None) => true,
        (Some(before), None) => before.py.is_none() && before.input_text().is_empty(),
        (None, Some(after)) => after.py.is_some() || after.input_text().is_empty(),
    }
}

/// The wire input for a cell, or `None` when the formula bar would not read it back as the same
/// value (a typed number is exact; text that parses as a number is skipped).
fn wire_input(cell: &Cell, system: DateSystem) -> Option<CellInput> {
    if cell.py.is_some() {
        return None;
    }
    if cell.formula.is_some() {
        return Some(CellInput::Auto(cell.input_text()));
    }
    match &cell.value {
        // Shortest round-tripping form, so the peer's parse lands on the same `f64`.
        Value::Number(number) => Some(CellInput::Auto(format!("{number}"))),
        Value::Bool(flag) => Some(CellInput::Auto(if *flag { "TRUE" } else { "FALSE" }.to_owned())),
        Value::Text(text) => {
            let parsed = parse_input(text, system);
            (parsed.value.as_text() == Some(text.as_ref())).then(|| CellInput::Auto(cell.input_text()))
        }
        Value::Empty => Some(CellInput::Blank),
        Value::Error(_) | Value::Array(_) => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gridcraft_model::{Preserved, PreservedPart};

    #[test]
    fn an_image_carries_the_kept_drawing_anchors() {
        let vml = concat!(
            "<xml xmlns:v=\"urn:schemas-microsoft-com:vml\" xmlns:o=\"urn:schemas-microsoft-com:office:office\" xmlns:x=\"urn:schemas-microsoft-com:office:excel\">",
            r#"<v:shape id="_x0000_s1025" style="position:absolute;margin-left:7.50pt;margin-top:60.00pt;width:96.00pt;height:80.00pt"><x:ClientData ObjectType="Checkbox"><x:SizeWithCells/><x:Anchor>1, 0, 4, 0, 3, 0, 8, 0</x:Anchor></x:ClientData></v:shape>"#,
            "</xml>",
        );
        let mut workbook = Workbook::new();
        {
            let sheet = workbook.sheet_mut(0).expect("a sheet");
            sheet.preserved = Some(Arc::new(Preserved {
                vml: Some(PreservedPart {
                    name: "xl/drawings/vmlDrawing1.vml".into(),
                    content_type: "application/vnd.openxmlformats-officedocument.vmlDrawing".into(),
                    data: vml.as_bytes().to_vec().into(),
                    rels: vec![],
                    dxfs: vec![],
                    num_fmts: vec![],
                }),
                ..Default::default()
            }));
        }

        let image = Document::new(workbook).image();
        assert_eq!(image.kept.len(), 1, "the sheet's kept drawing travels in the image");
        assert_eq!(image.kept[0].key, SheetKey(0));
        assert!(!image.kept[0].drawings.is_empty());
        assert!(image.kept[0].parts.vml.is_some(), "the drawing's own bytes travel too");

        let json = serde_json::to_string(&image).expect("an image serialises");
        let back: DocumentImage = serde_json::from_str(&json).expect("and parses back");
        assert_eq!(back.kept, image.kept, "the anchors and the drawing bytes survive JSON");
    }

    /// A line edit's rewrite list is the graph's answer: a formula is named when it reads the
    /// edited sheet at or past the line, whatever half of the sheet it sits in.
    #[test]
    fn a_line_edit_rewrites_the_formulas_the_graph_names() {
        let mut workbook = Workbook::new();
        {
            let sheet = workbook.sheet_mut(0).expect("a sheet");
            for row in 1..=8u32 {
                sheet.cells.set(CellRef::new(row, 0), Cell::value(Value::Number(f64::from(row))));
                sheet.cells.set(CellRef::new(row, 1), Cell::formula(Formula::new(&format!("=A{}", row + 1))));
            }
        }
        let mut calc = Calc::default();
        calc.recalc_all(&mut workbook.clone());

        // A line before row 2 makes every one of the eight formulas read past the line, and each
        // moves down with the data it reads.
        let plan = line_rewrite_plan(&calc, &workbook, 0, adjust::Axis::Rows, 1, 1, true);
        assert_eq!(plan[0].len(), 8, "every formula reads past the line");
        assert!(plan[0].iter().all(|c| c.row >= 2), "and is carried to the row it lands on");
        // A line below everything moves no formula and nothing reads past it: the list is empty.
        let plan = line_rewrite_plan(&calc, &workbook, 0, adjust::Axis::Rows, 9, 1, true);
        assert!(plan.iter().all(Vec::is_empty), "nothing is reached below the data");
        // A line before row 7 names the three formulas that read past it, carried to their rows,
        // and not the five above whose references end before the line.
        let plan = line_rewrite_plan(&calc, &workbook, 0, adjust::Axis::Rows, 6, 1, true);
        let named: Vec<CellRef> = plan[0].clone();
        assert_eq!(named.len(), 3, "the three formulas below the line are named");
        assert!(named.iter().all(|c| c.row >= 6), "and carried past the line");
    }
}
