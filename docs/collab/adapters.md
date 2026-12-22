# Adapter plan — pinned on the `craft-live` contract

The RFC-0020 live-session contracts are a crate, `craft-live` (`crates/live` in `craft-libs`), not
a plan any more. The upstream PR is open (`storytold/craft-libs#8139`, head `a2dacd5e`) and the
merge is not on the critical path (ADR-0027), so the adapter pins by ADR-0016 §3 — the documented
house-rule-10 exception — and moves onto the shared contract now. The shared text backend
`craft-crdt` is its own open PR (`#8201`, head `410d71b4`); both are pinned at the fork's union
head `83724dbd`, one revision, because `craft-crdt` takes `craft-live` by `path`. Re-pinning to the
`storytold` merge commits stays its own change once #8139/#8201 land.

This page records the app-side increments and how the closed `#3613` branch maps onto the contract
surfaces, so the adapter PR starts from an inventory instead of a rewrite.

### Pin record (ADR-0016 §3)

| crate | source | revision |
|---|---|---|
| `craft-live` | `https://github.com/copoka/craft-libs` branch `repin/live-8139-8201` | `83724dbd82aaa851b807a96b477b43b33e072052` |
| `craft-crdt` | `https://github.com/copoka/craft-libs` branch `repin/live-8139-8201` | `83724dbd82aaa851b807a96b477b43b33e072052` |

These are the only `craft-libs` crates outside the single merged `storytold` revision
(`842aedc3b7fdd1500d095ba4fd62a7b60e8b04da`). `83724dbd` is one merge commit whose first parent is
#8201's head `410d71b4` and whose second is #8139's `a2dacd5e`; the two heads diverged after the
shared base `bd573ed6`, and `craft-crdt` depends on `craft-live` by path inside the same checkout,
so one revision keeps one copy of every contract type in the graph. Condition to lift the pin:
`#8139`/`#8201` merged on `storytold/craft-libs` `main`; then move both crates onto the merged
revision in its own PR.

Base: fork `main` `640fbf22` (the reachable base this branch is built and pushed on).
Branch: `collab/integration` (the truth line).

## Increment 1 in this branch: `crates/collab-adapter`

One crate, app side only, no protocol type and no transport:

| piece | what it does |
|---|---|
| `SheetKey` | a session-stable sheet identity; the initial sheets are keyed by position, an added sheet carries the key the author chose. A rename or reorder does not retarget an edit. |
| `ChangeSet` | the ordered unit: `version`, `actor`, `origin` (edit/undo/redo) and `ops`. JSON-serialisable as-is. |
| `Op` | cell write (`Auto` input like the formula bar, or `Blank`), merge, unmerge, style (`SetStyle`, carried as a value and interned by the receiver), picture (`SetPicture`), Python cell (`SetPython`, code and kept result), sheet rename, sheet add; `RestoreCell`/`RestoreStructure` are reserved for undo/redo. The envelope and `CHANGE_SCOPE` are unchanged: increment 16 only widened the operation set. |
| `Document::apply_ops` (internal) | validates the whole set on a copy of the workbook, commits only if every op succeeds, then recalculates with `gridcraft_calc::Calc`. Callers enter through `Replica::author` or `Replica::apply_remote`. |
| `Replica::author` / `apply_remote` | a viewer is refused locally; a remote version at or below the held one is a replay (duplicate), a gap is refused. |
| per-actor history | cell-only sets are inverted from exact cell snapshots; a cell's picture travels with its snapshot, and a formula's or Python cell's cached result is not part of the comparison. An undo is a new ordered change set and is refused when a peer changed — or wrote and then reverted — one of its cells; any remote write clears the redo stack. |

Scale in this increment: 5 conformance scenarios (two replicas converge on cells and formulas; a
structural command lands on both; a viewer is refused locally and still receives; undo reverses
only its actor's step; redo puts the step back on every replica) plus merge, add-sheet, replay,
version-gap, undo-conflict and wire-round-trip cases.

Not in increment 1, on purpose: row/column insert and delete, sheet delete/move, presence, roles
beyond the local viewer gate, commit to `.xlsx`, snapshots and reconnect. Three local limits to
know while reading the tests: typed dates do not apply their automatic number format yet (the
value is right, the cell format is not), a bare number typed into a percentage-formatted cell is
stored as-is instead of being divided by 100 the way the app's formula-bar rule does. (Volatile
functions — `NOW`, `TODAY`, `RAND`, `RANDBETWEEN`, `RANDARRAY` — used to be evaluated per replica;
since increment 85 their results travel in the ordered set's `Recalc` stamp, see STATUS §142.)

## Increment 2 in this branch: structural lines and sheets

| piece | what it does |
|---|---|
| `Axis` | `Rows` or `Cols` in the wire form, independent of the formula crate's non-serialisable `adjust::Axis`. |
| `Op::InsertLines` / `Op::DeleteLines` | insert or delete `count` rows/columns before/at a 0-based index. Cells move, and every formula, legacy array range, defined name and sparkline source that refers into the sheet is rewritten with the formula crate's `adjust` — the model rule this crate applies (see increment 5; upstream's command path has its own equivalent implementation). |
| `Op::DeleteSheet` / `Op::MoveSheet` | remove a sheet (references to it become `#REF!`, its scoped names go, later scopes shift) or move it to a new position. A delete refuses to leave the workbook without a visible sheet; both refuse a protected structure. |
| `DocumentImage` | the workbook plus the `SheetKey` order at one point of history. A structural edit cannot be inverted cell by cell — a deleted row's content is gone and other sheets' references have been rewritten — so the step records the image on both sides. |
| `Op::RestoreStructure` | reserved for undo/redo; replaces the workbook and key order with an image. |
| structural undo | accepted only while the document still equals the step's `after` image, so a peer's later write is refused with `EditError::StructureChanged` rather than silently overwritten. A remote structural set still clears the receiver's history, because its images no longer describe the document. |

Scale in increment 2: row insert/delete, column insert, sheet delete, sheet move, structural
undo and redo with convergence on two replicas, a refused structural undo after a peer write, a
wire round trip of a structural set and of its image, and the last-sheet refusal.

Limits of this increment, closed or refused by increment 5 below: floating objects, PivotTables,
a table's column list on whole-column insert, Python `xl(...)` literals and `Sheet::preserved`.

## Increment 3 in this branch: presence and the relay's role check

| piece | what it does |
|---|---|
| `PresenceKind` / `PresenceValue` | the ephemeral kinds RFC-0020 names for a sheet: active sheet, cursor, selection and viewport. A value fixes its kind, so a cursor cannot be stored under the selection key. |
| `Presence` | latest-wins state per peer and kind, a snapshot for a joining peer, immediate removal on leave and a TTL expiry driven by a caller-supplied tick. It has no serde form and never enters a `ChangeSet` or a `DocumentImage`; announcing does not change the document version. |
| `Room` | the relay seam: `join`/`grant`/`revoke` hold the role the server read from the token, `announce` accepts presence from viewers too, and `submit` applies the role to every set. |
| `Room::submit` | the author is overwritten from the session (`sub`), never taken from the change set; a viewer is refused with `ApplyError::Forbidden` even if it bypasses `Replica::author`; a reserved undo/redo op is refused with `ApplyError::ReservedOp` even from an editor. |

Scale in increment 3: latest-wins per peer and kind, presence leaves the document and version
untouched, a viewer is visible in presence but refused on the relay, a forged author is ignored,
revocation drops both write access and presence, a joiner receives the others' presence, a silent
peer expires after the TTL, and an editor cannot smuggle a reserved op through the relay.

Limits of this increment: the room is an in-process conformance double, not the transport; it does
not assign versions or dedupe replayed sets, which stay behind the session trait. Role changes take
effect through `grant`/`revoke` only, as ADR-0008 requires a new token.

## Increment 4 in this branch: commit `.xlsx` and reconnect

| piece | what it does |
|---|---|
| `Commit` | the saved workbook bytes plus the session `version` and `SheetKey` order. The cabinet stores only `bytes`; the envelope keeps the rest, because the model has no stable sheet id and the file handed over must stay a plain `.xlsx`. |
| `Replica::commit` | writes the current workbook through the app's own `gridcraft_xlsx::write_xlsx`, so styles, formulas, tables and the rest go through the normal save path. |
| `Replica::from_commit` | reads a snapshot back, restores the keys and version, recalculates the caches and starts with empty history — a fresh join. |
| `Replica::reconnect` | replays the ordered sets after the held version. A set at or below it is a replay and changes nothing, the first gap stops with `VersionGap`, and the replica keeps its own undo history because it is the same client. |

Scale in increment 4: a commit round-trips values, a formula, a merge and an added sheet's key; a
reconnecting replica applies only the missed sets and tolerates a full replay; a gap leaves it where
it was; a snapshot plus its tail reaches the author's values; and a reconnect keeps the client's own
undo step usable.

Limits: the commit carries the modelled workbook, so the `Sheet::preserved` and sheet-file-id limit
of increment 2 still applies to a saved file; the version and key order travel outside the file; an
external file change still belongs to the cabinet's `409` path, not to this crate; the reconnect
tail is whatever the relay keeps, and compaction is its concern.

## Increment 5 in this branch: the structural limits, carried or refused

The rule for a line edit lives in `gridcraft-model` — `Sheet::shift_features`,
`Workbook::rewrite_refs`, `Sheet::rewrite_attached_refs`, `Table::shift_columns` — and this crate
calls it. Upstream `main` (`a812c942`) rewrote the same rule in place in
`crates/engine/src/cmd/sheet.rs` (`shift_sheet_features`, plus rehosted conditional-format and
validation formulas and the pivot data index) while this branch moved it to the model. The two
versions are close but not one: the model rule adds the floating-object anchor modes and the table
column list, upstream's adds the rehosted rule formulas and the pivot index. The branch therefore
leaves the two engine files at their base and keeps the model rule for replicated changes; moving
the command path onto the model rule is the next follow-up against upstream's new code.

| piece | what it does |
|---|---|
| floating objects | a chart, image, shape, slicer or form control follows its anchor per its `AnchorMode`: absolute stays, move-only follows and keeps its size, move-and-size is re-fitted to the lines it lands on; a deleted anchor line collapses onto its replacement. A chart's series, categories, name, bubble sizes and source block, and a control's linked cell, are rewritten with everything else. |
| PivotTables | the report anchor and the area it last wrote follow the lines; a range source grows or shrinks, a table or defined-name source keeps its text. A PivotChart's `Sheet!PivotTable` link follows a sheet rename. |
| tables | whole-column insert inside a table adds a column whose name no other column shares, and whole-column delete removes the matching columns. |
| Python `xl("…")` | literals are rewritten through `gridcraft_model::python::rewrite_xl`; a deleted or resized reference makes the cached result stale, so the cell becomes new code (`#BLOCKED!`) and its spill goes. |
| `Sheet::preserved`, `file_id`, `uid` | `file_id`, `uid` and the non-drawing `preserved` parts never cross the wire; a receiver of `Op::RestoreStructure` keeps its own per `SheetKey`. The drawing parts travel in `DocumentImage::kept` (increments 10–11). A commit still carries the whole `preserved`, because the bytes go through the app's `write_xlsx`. |

Refusals keep a set honest, and none leaves the document moved:

- `ApplyError::Unsupported` — a Python rewrite whose new code would not fit one cell (the whole
  set is refused). A malformed kept drawing anchor is refused the same way on a line edit.
- `ApplyError::Stale` — an `Op::RestoreStructure` image whose recorded `version` is at or after the
  set that carries it. An image can only be a state the document has already been through, so a
  peer cannot teleport the session into an arbitrary workbook.

Scale in increment 5: a chart under move-and-size, move-only and absolute anchors on two replicas,
with its series rewritten; a table gaining a column; a pivot's anchor, last-written area and
source; a Python literal growing, and a lost reference blocking its cell; a rewrite that would not
fit; a structural undo that keeps the receiver's file id and kept parts; and a stale image refused.

## Increment 6 in this branch: the engine half on the model rule

The command path now calls the same rule as a replicated set. `home.insertRows`/`insertColumns`,
`home.deleteRows`/`deleteColumns`, Insert/Delete Cells and a cut-move use `Sheet::shift_features`,
`Table::shift_columns`, `range_after` and `Workbook::rewrite_refs`; the engine's copies
(`shift_sheet_features`, `shift_anchor`, `map_range`, `shift_table_columns` and the body of
`rewrite_all_formulas`) are gone. An app command and an `Op::InsertLines`/`Op::DeleteLines` now
move one document.

The port lives on `fork:engine/adapter-increment6` (fork PR `copoka/gridcraft#9`), not on `#5230`.
Upstream `main` rewrote `crates/engine/src/cmd/sheet.rs` and `edit/paste_special.rs` in place, so a
branch that edits them conflicts at merge time; carrying it on `#5230` would break the
`merge-tree`-clean invariant the workflow-scoped push already forced (`STATUS.md` §41). The branch
is the source and the semantic patch
`20261208/gridcraft-5230-increment5-on-main.patch` is the main-side starting point.

Four conformance cases build one document with a formula, a merge, a chart, a Python `xl(…)`
literal, a sized first row and column, and a table, run the command and the matching change set on
two copies, and compare the workbooks. Two behaviours that used to be engine-side are now in the
model rule (`Sheet::insert_lines`): a new line takes the format of the line before it (size and
style, with `hidden`/`outline`/`collapsed` reset), and a column inserted inside a table writes the
new column's name into its header cell. A column move still calls `Sheet::shift_features` alone, so
it inherits and names nothing.

## Upstream `main` `eef35f26` on the integration line (2026-12-08)

The engine half now sits on upstream's rewritten command files. A linear content commit
(`308bbbda`, `collab/integration`) carries main's tree plus these changes; a merge commit cannot be
pushed to the fork without the `workflow` scope, because its diff against one of its parents
changes `.github/workflows` — measured both ways, so `.github` stays at the branch base.

- The removed engine copies (`shift_sheet_features`, `shift_anchor`, `map_range`,
  `shift_table_columns`, the bodies of `rewrite_all_formulas`/`rewrite_python_refs`) stay removed;
  the commands call `Sheet::shift_features`, `Table::shift_columns`, `map_range` (the model's
  `range_after`) and `Workbook::rewrite_refs`. Engine `rewrite_all_formulas_many` applies the model
  rule once per edit; the adapter's `rewrite_attached` is now the same single call.
- The model rule is built on main's single reference walker, `Workbook::rewrite_references`, and
  adds what that walker leaves to the caller: the legacy array ranges and the `xl("…")` literals.
  `Sheet::rewrite_attached_refs` is gone — sparkline and PivotTable sources move in the walker, so
  no pass adjusts them twice.
- The model rule gained what main added since the fork base: conditional-format and validation
  formulas are re-hosted when a rule's ranges move (`rehost_rule`, with the rule formula shifted
  relative to the new top-left), and GETPIVOTDATA value cells move with lines inserted or deleted
  inside their report.
- `crates/model/src/features.rs` keeps `TableColumn: Default` (used by `Table::shift_columns`), and
  `crates/model/src/lib.rs` keeps the `shift` module; both are additive to main.
- The four parity cases compare a command with the matching `Op::InsertLines`/`Op::DeleteLines` on
  one document, and column cases carry a table: line-format inheritance and the header-cell name of
  a new table column are part of the model rule, so the two paths agree on them.

The next `main` drift will conflict again in the same four files: the branch has no merge parent,
so git's merge base stays at `640fbf22`. The standing method is this content commit, not a merge.

Gate on that line (2026-12-08, 17:18Z): head `83a95393`, fork PR `copoka/gridcraft#10`
`MERGEABLE`/`CLEAN`, 0 unresolved; CI run 48116602535 (all ten steps), Nix 48116602510,
SonarCloud 48116602555, Packaging lint 48116603064 and House rules 48116602630 green. This closes
increment 6 on the integration line; `#5230` stays `c78da13f`, docs-only and `merge-tree` clean
against `origin/main`.

## Increment 8 in this branch: convergence with tables and structural edits

Four ordered-session cases with two and three clients run against a workbook that holds a table
`A1:C5`, named headers, four data rows and `SUM(A2:A5)` beside it:

- three clients insert a table row, insert a table column and delete a row; every peer ends at the
  same workbook, the table range `A1:D5`, the same column names (`Alpha`, `Column4`, `Beta`,
  `Gamma`), the new name in its header cell and the sum still `100`;
- three clients move sheets back and forth; the key order agrees on every peer, the table stays on
  its sheet and a `Data!A1` reference still reads `5`;
- a cell write ordered before a table row delete goes away with its row, and a later cell write
  refuses the deleter's structural undo (`StructureChanged`) instead of dropping the write;
- a later structural edit (delete a table column) clears an earlier client's structural undo
  (`NothingToUndo`): its recorded image no longer describes the document.

The tests carry an in-process `Session` that authors one set on its replica and delivers it to the
rest, standing in for the transport's ordered submission; the adapter still has no version
assignment or replay dedupe of its own.

## Increment 9 in this branch: kept drawing anchors follow a line edit

A line edit no longer refuses a sheet whose kept content draws form controls or embedded objects.
The file-format crate (`gridcraft_xlsx::snapshot_kept_drawings` / `shift_kept_drawings`) reads the
raw anchors before the edit and writes the moved ones after it:

- a VML `x:Anchor` (left column, left offset, top row, top offset, right column, right offset,
  bottom row, bottom offset) in each kept `<v:shape>`'s `x:ClientData`, plus the shape's
  `margin-left`/`margin-top`/`width`/`height` style;
- the DrawingML `<anchor>` `from`/`to` markers in the kept `<controls>`/`<oleObjects>` elements,
  with their offsets in EMU.

Both use the modelled-object rule (`gridcraft_model::shift::shift_object_anchor`): an absolute
anchor stays, a move-only one follows its top-left line and keeps its pixel size, a move-and-size
one is re-fitted to the lines it lands on, and a line deleted under an edge collapses that edge
onto its replacement. A malformed anchor refuses the set (`ApplyError::Unsupported`) rather than
leaving the drawing at stale coordinates.

At increment 9 the kept parts were not in a `DocumentImage`, so a structural undo of such a line
edit was refused (`ApplyError::Unsupported`) instead of restoring the grid without moving the
drawing back. Increment 11 lifts that refusal by carrying the drawing parts in the image.

Scale in increment 9: a kept VML drawing with move-and-size, move-only and absolute shapes and a
kept control anchor, delivered to a peer, with every anchor asserted on both replicas; the
structural undo was refused and the version did not move (increment 11 makes it go through).

## Increment 10 in this branch: kept anchors travel in a document image

`DocumentImage` now carries each sheet's raw kept-drawing anchors (`SheetKeptDrawings`): the VML
`x:Anchor` and style position of every kept `<v:shape>` and the DrawingML `from`/`to` markers of
the kept `<controls>`/`<oleObjects>`. The snapshot is the same `KeptDrawings` the line edit reads,
so the value survives JSON and a receiver can move its own kept parts to the recorded positions.
`gridcraft_xlsx::restore_kept_drawings` writes an image's anchors into the receiver's kept parts; a
part the receiver does not hold is skipped rather than created. The file-format helper
(`snapshot` / `shift` / `restore`) is the one the engine's Insert/Delete Rows/Columns commands and
the adapter both call, so the command path and the replicated path move one drawing.

At increment 10 the kept parts themselves stayed local provenance: an image recorded where they sit,
not their bytes, so a structural undo was still refused (`ApplyError::Unsupported`) until the parts
travelled too (increment 11). `same_image` compares the workbook and the key order only: the anchors
derive from line sizes a later cell set can change without moving a drawing.

Scale in increment 10: an image carrying a moved kept anchor is serialised, sent and applied on a
receiver whose own VML sits at different rows; the receiver's kept part moves to the image's anchor.

## Increment 11 in this branch: the kept drawing parts travel in a document image

`DocumentImage` now carries the kept drawing *parts* themselves, not only their anchors.
`SheetKeptDrawings` keeps its `drawings` (the anchors) and adds `parts: KeptDrawingParts` from
`gridcraft_xlsx::snapshot_kept_parts`:

- the sheet's kept VML drawing (bytes and its own relationships);
- the kept `<controls>`/`<oleObjects>` elements, in file order;
- the parts the VML and those elements reach (preview images, OLE binaries) and the sheet
  relationships the elements name — with a kept PivotTable's `dxfs`/`numFmts` preserved, so a
  drawing sheet that also keeps one is not corrupted on the round trip.

In `Op::RestoreStructure`, `keep_local_provenance` still keeps the receiver's non-drawing parts, and
`gridcraft_xlsx::restore_kept_parts` installs the image's drawing parts over them: the image's bytes
already sit at the recorded anchors, so a structural undo recreates the drawing even on a replica
that joined from the change sets and never held a copy. `restore_kept_anchors` stays for an image
without drawing bytes and moves the receiver's own parts instead. With the parts now on the wire,
`Replica::inverse` no longer refuses a structural undo of a line edit on a sheet with kept form
controls or embedded objects; the `line_sheets` bookkeeping in the step went with the refusal.

Scale in increment 11: a line edit and its undo on a replica that began without the kept drawing —
the peer gains the VML at the undo's pre-edit anchor after the undo set is serialised and applied;
the increment-9 two-replica line edit now undoes on both, with the moved anchors back at their
pre-edit rows.

## Increment 12 in this branch: the shared contract and per-user history

This increment makes the adapter depend on `craft-live` and removes the last local duplicates of
contract types:

| piece | what it does |
|---|---|
| `Role` | now `pub use craft_live::Role` (`View`, `Comment`, `Edit`). The former local `Owner` is `Edit`; owner-only policy lives on the relay, as the contract puts it there. `RoleWrite::can_write` refuses every role but `Edit`. |
| `ChangeSet::to_body` / `from_body` | the ordered set travels as the contract's opaque `Body::Command { scope: CHANGE_SCOPE, payload }` (`serde_json`), and a `Crdt` or `Frame` body is refused by name, so one room can carry both the command stream and text. |
| `PresenceValue::to_payload` / `from_payload` | presence travels as the contract's opaque `(kind, payload)` pair; a cursor cannot cross into the selection kind because the decoded value's kind must match the slot. |
| per-user history | `Replica` keys undo/redo by the set's author (`History` behind `author_as`/`undo_as`/`redo_as`). A session that relays several users through one replica undoes the requesting user's last step and leaves every other user's stack intact. A remote write clears every user's redo; a remote structural set clears every user's history, as before. |

Scale in increment 12: a change set round-trips through `Body::Command`, and a `Crdt`/`Frame` body
is refused; two replicas exchange one set through `craft_live::MockHub` — the relay refuses the
command until its scope is locked, then acknowledges a durable sequence, and a joiner reading
`Join::After(0)` gets the set in its tail and converges; a viewer publishes a cursor through the
contract's opaque payload and the snapshot decodes it back; and one authoritative replica relays
two users, each undoing only their own step.

Limits: the app still applies sets through `Replica`; the transport and leases are the contract's
backend (`MockHub` here, a relay in production), and the adapter reads the relay's sequence to
number its sets (increment 13). `craft-live` is pinned to the fork branch by ADR-0016 §3 until
`#8139` merges.

## Increment 13 in this branch: the relay assigns the version

Increment 13 moves version assignment and replay dedupe onto the relay behind `craft_live::Session`:

| piece | what it does |
|---|---|
| `Proposal` | the versionless wire payload (`actor`, `origin`, `ops`) a session submits. `to_body`/`from_body` use the same `Body::Command` under `CHANGE_SCOPE`; an older full-`ChangeSet` body also decodes, and its self-numbered `version` is ignored, because only the relay's sequence counts. |
| `ChangeSet::from_entry` | reads a relay `Entry` and takes `entry.sequence` as `ChangeSet::version`: the relay, not the author, assigns the ordered position. |
| `Replica::submit` | acquires `CHANGE_SCOPE` for one command (`CHANGE_LOCK_MS`), submits a `Proposal`, gets the relay's `Sequence`, releases the scope and applies the same operations locally at that version. If the relay sequenced the set past the document's next position, `SubmitError::Gap` is returned and nothing is applied; the set is already in the relay history, so the caller replays the missing tail or reloads a `Commit` snapshot. |
| `Replica::apply_entry` / `apply_entries` | applies relay entries oldest first with the rules of `Replica::reconnect`: an entry at or below the held version is a duplicate and never moves the version, and the first gap is `ApplyError::VersionGap`, after which nothing applies. |

Scale in increment 13: two clients write through one `MockHub` sequence — ann submits at 1, bob
joins `Join::After(0)`, applies the tail and submits at 2, and ann reads bob's entry from
`Join::After(1)`; replaying the same entry is a duplicate and the version stays; skipping an entry
is a gap, and a compacted `Commit` snapshot carries the relay version.

## Contract surfaces this adapter must meet

1. **Session.** Ordered submission with opaque scope locks; `crdt.*` passthrough. `ChangeSet` is
   the ordered payload this crate applies; the transport, leases and version assignment stay
   behind the contract trait.
2. **Presence.** Ephemeral latest-wins per peer and kind, never in the document, allowed without
   edit permission. `Presence`/`Room` are the app-side seam; `SheetKey` is the sheet identity
   presence carries.
3. **Text.** `Texts` behind the engine; `craft-crdt` is the replicated character sequence behind
   the adapter's store, and the differential oracle still guards the engine against the contract's
   reference one. The adapter's `TextStore`/`TextDraft` are the app end of the contract; the engine
   stays unnamed by the app.
4. **Commit and roles.** Save stays the app's `.xlsx` path; `Replica::commit`/`from_commit` are the
   file seam and `Room::submit` is the authoritative role check. The transport's JWT, lease,
   revocation and snapshot compaction belong to the contract.

Anything that needs a new contract surface is an issue on `craft-libs`, not a local fork.

## Increments 14–15 in this branch: the app room over the relay

The first consumer of the adapter is the app itself, behind the `collab` feature (off by default;
`GRIDCRAFT_LIVE_ROOM` names the document, `GRIDCRAFT_LIVE_ACTOR`/`_ROLE` the client, and since
increment 15 `GRIDCRAFT_LIVE_URL`/`_TOKEN` the relay).

| piece | what it does |
|---|---|
| `apps/gridcraft/src/live.rs` | `LiveRoom`: one `Replica` per room, connected over the `craft-live` contract. A 250 ms tick pumps the relay tail on the admitted session (`Relay::tail_after`), then diffs the engine workbook against the replica and submits one ordered set through `Replica::submit`. No difference — no publish; a `Connecting`/`Down` link refuses the tick, and a relay error marks the link down and rejoins with `Join::Session`. Since increment 24 a formula-bar commit queued in `SheetApp::text_entries` is entered through `Texts` first, and the tick drops that address's `Cell`/`SetStyle`/`SetPython`, so a text entry moves no version and takes no lock. |
| `crates/collab-server` | `LiveRelay`: the authoritative replica, the ordered journal (`Body::Frame`), locks and presence behind `Session`/`Presence`; `Server`: RFC 6455 + HS256 JWT host side; `RemoteSession`: the client half over the same traits. The app dials `GRIDCRAFT_LIVE_URL` with `GRIDCRAFT_LIVE_TOKEN`. The journal compacts from the front: an evicted set advances a base replica, and a client that resumes below the compaction point receives a `Snapshot` frame (`Replica::apply_snapshot`) before the remaining tail. Compaction keeps every set's version; only the journal's oldest retained set moves. Since increment 27 `LiveRelay::open` keeps the journal and the version counter in a framed log (`crates/collab-server/src/store.rs`): a sequenced set is flushed before its reply, compaction writes the snapshot with the version it was taken at, and a restart restores the document, the retained tail and the join sequence; the in-memory constructors stay for tests and hosts that persist elsewhere. Since increment 31 `Rooms` counts the sockets bound to each room and `Server::serve_rooms` unloads a room no socket has held for the configured TTL (`Rooms::with_idle_ttl`), leaving durable data on disk. |
| feed scope | cells (value text, formulas, blanks), merges, styles, pictures, Python cells and sheet add/rename/delete/move. Text the formula bar would parse as a number is still skipped rather than retyped. A remote apply replaces the active workbook, rebuilds the calc index and clears local undo/redo. |
| `crates/ui-egui/src/collab.rs` | the participant window from the shell's `View` (name, role, place, version), the view-only gate: a `View`/`Comment` client is refused every `undoable` command and `edit.undo`/`edit.redo` in `SheetApp::run`, and the `TextEntry` a formula-bar commit queues for the shell. |
| presence | the adapter's `PresenceValue`, published per kind only when it changes; the panel reads the relay's snapshot. |
| tests | 18 room cases over one `MockHub`, 36 transport/integration cases in `crates/collab-server/tests/it` (5 of them a restart on the stored log), 11 crate unit cases, 67 adapter conformance cases and 3 UI cases behind `collab`. |

The app's non-test path uses the WebSocket/JWT relay; `MockHub` stays only in tests. A viewer
joining a room with history adopts the room's document rather than its own file.

## Mapping of the closed `#3613` branch

| branch module | under this adapter |
|---|---|
| `crates/collab` | relay-side session; becomes the server half behind the session trait, unchanged as a backend. |
| `crates/collab-server` | relay: transport, JWT, journal and snapshots. The app names it only at its composition root. |
| `crates/collab-client` | client session state (pending queue, resend, recovery). Its `Synced::apply_remote` becomes this crate's `Replica::apply_remote`; `Texts` replaces its text path. |
| `crates/collab-web` | browser transport; follows the web-host session messages. |
| engine/model/calc hooks | app-side policy; the equivalent of `apply_remote`/`apply_values` is this crate's commit path for now. |
| `ui-egui` glue | presence rendering and the viewer gate; the widget comes from the contracts slice. |

## Increment 18 in this branch: one-time-key invites on the relay

`LiveRelay` now implements `craft_live::Invites` over the same authoritative state, so a room can
share a document without minting a second backend:

- `mint` returns the public `Invite` and an opaque one-time `InviteKey` (128 bits from a freshly
  seeded `RandomState`, never derived from the document or the counter), with an optional absolute
  expiry.
- `arrive` previews the link — document, access, expiry and `redeemable` — and never consumes it.
  A redeemed, revoked or expired invite still previews its room, with `redeemable = false`.
- `open` redeems atomically: exactly one redeemer wins; a second redeemer is `AlreadyRedeemed`,
  and a retry by the same redeemer replays the same `Grant` (`OpenOutcome::Replayed`) instead of
  issuing a second one.
- `revoke` kills an unredeemed key but leaves a grant already issued untouched; `revoke_grant` is
  the separate call that ends that access. An expired key refuses redemption with `Expired`.
- `LiveRelay::advance_ms` moves the relay clock so lock TTL and invite expiry are deterministic in
  a test; the transport does not drive it.

The trait carries no session, so the relay cannot enforce "only an editor mints": authorization
stays on the transport (a mint request must arrive on an `Edit` session) and the host owns the
mint/arrive/open UI. Wiring the calls over the WebSocket (with the guest path for `arrive`/`open`
that needs no account) and the app's sharing surface are the next slice; the contract traits are
unchanged and `craft-live` stays at the pinned revision.

Scale in increment 18: four relay cases over one `LiveRelay` — preview-then-redeem with a single
winner and an idempotent retry, revoke of a key versus a grant, expiry after `advance_ms`, and an
unknown key/id refusal.

## Next increments

1. ~~Contracts land in `craft-libs`; add the session trait and pin one revision (house rule 10).~~
   Done in increment 12: `craft-live` is pinned by ADR-0016 §3 (fork branch) and re-pinning to the
   merge commit is its own change once `#8139` lands.
2. ~~Per-user history moves into the session; the room's version assignment and replay dedupe join it.~~
   Per-user history is in `Replica` (increment 12); version assignment and replay dedupe moved onto
   the relay behind `craft_live::Session` in increment 13 (`Replica::submit`, `apply_entry`).
3. Keep the truth line green on each `main` drift; re-pin to the `storytold` merge commit (and drop
   the ADR-0016 §3 exception) after `#8139`/`#8201` land — done once in the 2026-12-13 re-pin to the
   fork's union head `83724dbd`, which is what the next re-pin supersedes.
4. ~~Move the app room's relay from `MockHub` onto the transport (WebSocket, JWT, journal).~~
   Done in increment 15; `MockHub` stays in tests.
5. ~~Widen the feed beyond cells and sheet structure and compact a journal that rolled past its
   base.~~ Done in increment 16: styles, pictures, merges and Python cells ride the feed, and the
   relay hands a resume below the compaction point a `Snapshot` before the tail. A snapshot is
   larger than one change set, so the transport's frame limit (16 MiB) bounds the largest room a
   single snapshot can catch up.
6. ~~Poll the room on its admitted session and lift the one-frame snapshot ceiling.~~ Done in
   increment 17: `LiveRelay::subscribe` serves the tail on an admitted session (`Call::Subscribe`/
   `Reply::Tail`, `RemoteSession::subscribe`), and a snapshot above one part is split with a
   version/index/total header and reassembled before it applies.
7. ~~Give the room one-time-key invites behind `craft_live::Invites`.~~ Done in increment 18 on
   the relay; increment 19 carried the calls over the transport and added the host sharing
   surface. The `Texts` path (surface 4) landed in increment 21; see item 9.
8. ~~Map the document to its conversation behind `craft_live::Conversations` and carry it over
   the transport.~~ Done in increment 20: `LiveRelay` answers `conversation_for`, `read` (a
   `since` cursor is the replay) and `post`; the transport adds `Call::Conversation`,
   `Call::ReadConversation` and `Call::Post`, takes the author from the admitted session and
   refuses a non-editor post, so a viewer or commenter reads but does not post. The app's
   conversation panel is a pure view behind `collab`, like the participant and share panels. A
   backend that maps no conversation draws no panel.
9. ~~Give the room a lock-free text surface behind `craft_live::Texts`.~~ Done in increment 21:
   `LiveRelay` keeps one `RgaEngine` state per text id; `Call::{CreateText, ApplyText, ReadText}`
   carry the calls with an editor check, and `Reply::Text` returns the resolved string. A text is
   addressed by sheet key and address (`gridcraft:cell/<sheet>/<A1>` and
   `gridcraft:range/<sheet>/<A1:B2>`), so no registry travels. The adapter's `TextStore` is the
   client end and `Replica::apply_cell_text`/`apply_range_text` mirror a resolved string into the
   workbook without moving a version. Done in increment 25: the client's characters live in the
   shared `craft_crdt::CrdtText` engine (via `CrdtTexts`), so the sequence is the shared one and
   the address, document binding, op-id de-duplication and per-user history keep their behaviour.
   The relay keeps the contract's reference engine; every contract surface is wired.
10. ~~Give the shell a text editor over the surface: one formula-bar entry replaces this editor's
    run without moving a version or taking a lock.~~ Done in increment 23: `LiveRoom::set_cell_text`
    and `set_range_text` author the entry through `TextDraft::replace` (a re-entry tombstones only
    the run this editor wrote; a peer's concurrent run survives), and `ensure_writable` refuses a
    viewer or commenter before a draft changes. The resolved string mirrors into the replica
    through `apply_cell_text`/`apply_range_text`, so the ordered version does not move and the next
    ordered set still lands at the relay's head.
11. ~~Wire the egui formula bar's commit onto the text surface and skip the ordered feed for the
    text target.~~ Done in increment 24: a formula-bar commit (`from_formula_bar`) still runs its
    local `cell.set`/`range.fill`, and the UI queues a `collab::TextEntry` (one cell or the
    selection range) in `SheetApp::text_entries`; the shell drains the queue on its tick, resolves
    the sheet key and enters the string through `LiveRoom::set_cell_text`/`set_range_text`. The
    room remembers the address as a text target and its next ordered feed drops that address's
    `Cell`/`SetStyle`/`SetPython`, so the entry moves no version and takes no lock. In-cell typing
    and array entries stay on the ordered feed; a viewer or commenter never queues one because the
    document command is refused before the commit returns. The text surface carries the string, so
    a number format the local parse derives for an entry is not replayed as an ordered style set in
    that tick; the peer parses the same string when it adopts it.
12. ~~Make a sequenced set durable and the version counter outlive the process (RFC-0020 guarantees
    2 and 3).~~ Done in increment 27: `LiveRelay::open` keeps the room on a framed log
    (`crates/collab-server/src/store.rs`) — a snapshot record pairs a document image with the
    version it was compacted at, and each change-set record keeps its own version, so a restart
    restores the workbook, the retained tail and the join sequence. A set is flushed before its
    reply; a torn last record is never an acknowledged version and is dropped on open; a log that
    names another room or has a hole in its versions is refused instead of served. The lock-free
    text state and the invites/grants registries stayed process-local, and a client's
    unacknowledged submission was not de-duplicated by name across a restart: the text and name
    limits are closed in item 14, and the invites/grants registries remain process-local.
13. ~~Give the relay a healthcheck and metrics.~~ Done in increment 28: `crates/collab-server/src/health.rs`
    answers plain `GET /healthz` (JSON: status, version, contract, room and client counts, journal
    and store state, last durable version) and `GET /metrics` (Prometheus text) on the relay's
    listener, before the WebSocket upgrade and behind no token. The relay keeps appends,
    completions, snapshots, compactions and refusals counters; `Store` tracks the byte length it
    wrote, so a writer it does not know about is a named refusal and the room answers `degraded`
    with a 503 until a restart drops the foreign tail. The counters are process-local, and a
    host-wide room registry under one listener is the next step only if the cabinet serves several
    documents from one process.
14. ~~Make the text state durable and the submission name table outlive the process.~~ Done in
    increment 29: the contract keeps `TextState` opaque (no wire form, no constructor), so the log
    keeps the operations — `T` records for a text's creation and every merged insert or delete, no
    version — and recreates the state by replaying them through `RgaEngine` on open, flushing each
    before the state it produces is visible. A named chunked set is written as one `F` record
    carrying the cabinet session and the client's content-addressed name with the set, so the flush
    that acknowledged the version also makes a retry recognisable; `LiveRelay::submit_named`
    answers a remembered `(sid, name)` before it authors, and the transport asks `landed` before it
    buffers a part. A compaction rewrite carries the text records and the evicted names (`N`
    records). The table holds the newest 64 finished submissions; a retry older than the window is
    a fresh set. Health gained `texts` / `gridcraft_relay_texts`.
15. ~~Serve several documents under one listener.~~ Done in increment 30: `Rooms` keys a
    `LiveRelay` by the document it serves and `Server::serve_rooms` binds one address and port for
    all of them. The room is chosen when a connection joins: a path segment (`/room/<id>` or
    `/<id>`, which must agree with the token's document), or, with no path, the token's document
    or the one room that admits the session the first frame resumes. A connection is pinned to its
    room for its lifetime, so a call for another document is `wrong_doc`. Each room keeps its own
    journal, snapshot, health and roles: a viewer in one room holds no role in the next, and
    `Rooms::remove` stops new connections and probes for a room while its neighbours keep serving.
    `/healthz` and `/metrics` answer the listener's totals and each room's view; `/healthz/<id>`
    and `/metrics/<id>` answer one room, and an unknown room is a 404. With one room the answers
    are the single-room ones, so a host that runs one document is unchanged. The `craft-live`
    surface is untouched.
16. ~~Give an idle room a TTL, without touching one a client holds.~~ Done in increment 31: the
    registry tracks a socket count and an idle clock per room (`crates/collab-server/src/rooms.rs`),
    because a session outlives its socket — a reconnect resumes it — so the admitted sessions
    cannot say whether anyone is still reading. `attach` counts a connection when it binds (a path
    at the handshake or the first frame), `detach` starts the idle clock when the socket ends, and
    `reap(now_ms, ttl_ms)` unloads only rooms with zero connections whose clock has run the TTL; a
    room seen empty for the first time only starts its clock. `Rooms::with_idle_ttl` lets
    `Server::serve_rooms` sweep from the accept loop (every `ttl/4`, 50 ms–5 s), and an embedder
    with its own clock calls `reap` itself. Unloading drops the registry handle, not the data: a
    durable room's log and counter stay, and reopening the path restores them. The journal
    threshold, the snapshot/version pairing and the "no payloads or tokens in logs" rule are
    unchanged.
17. ~~Put TASK §8's workbook through the socket at scale and hand its commit to a third party.~~
    Done in increment 39: `crates/collab-server/tests/it/big_workbook.rs` (env-gated by
    `CRAFT_BIG_WORKBOOK=1`; its LibreOffice phase by `CRAFT_XLSX_OPEN=1`) seeds three sheets of ten
    thousand rows as one 19.4 MB set, joins a peer through the assembled split snapshot, converges
    two mass pastes and an editor's undo, resumes a dropped session on the retained tail, and
    compares every cell and formula text of the room's commit with LibreOffice's own reading.
    Authoring that set exposed `Replica::capture`'s quadratic de-duplication of a set's cells; it
    now keeps the first-occurrence order through a `BTreeSet` and walks the set once. Two bounds
    the measurement names: a client that misses more sets than the journal keeps is caught up by a
    snapshot, and that jump clears its local history — the "reasonable limits" TASK §4 allows; and
    `History::mark_touched` is quadratic in a set's changed cells against a user's recorded ones,
    so a peer's hundred-thousand-cell paste is the next cost to watch. Both were closed by the two
    2026-12-13 measures recorded below; what remains of the item is the graph rebuild a structural
    set pays.
18. Recalculate a content set, not the workbook. Done in increment 42: the `Calc` graph is kept in
    `Document`, a content set evaluates its own cells and their dependents, and a structural set
    keeps the wholesale rebuild. The rebuild was still superlinear in the formula count (21–302 ms
    for 10 000–80 000 formulas) and off the typing path; increment 43 (below) takes it off the
    structural path too.

## 2026-12-13 — the re-pin to the craft-libs #8139/#8201 union head

- **The pin.** `craft-live` and `craft-crdt` move from `copoka/craft-libs 269f4327` to `83724dbd`,
  on the fork branch `repin/live-8139-8201` (ADR-0016 §3). `Cargo.lock` moves both sources to that
  rev and nothing else; `cargo metadata --locked` passes. Neither crate's manifest changed between
  the revs, so the lock gains no package entry.
- **Ancestry.** `83724dbd` is a merge whose first parent is `410d71b4` (#8201's head, the older
  pin's descendant: `269f4327..83724dbd` is eight commits) and whose second is `a2dacd5e` (#8139's
  head). #8201's branch was folded fast-forward onto it, so `storytold/craft-libs#8201` reads head
  `83724dbd`; #8139 stays `a2dacd5e`. Nothing was merged into `storytold/*`.
- **What the rev adds** over the old pin (`crates/live` + `crates/crdt`, 555+/73−): `TextState`
  becomes a chunked state (`Option<Arc<Chunk>>`) with `from_ops`/`ops` and an iterative chunk
  release; `craft-crdt`'s engine gains the review-round fixes, and the conformance suite grows by
  nine cases. The `Texts` trait itself is unchanged in `lib.rs`, which is why the adapter's
  `TextStore` needed no edit.
- **Checks** (host `agents`, synced tree, `umask 022`, `-j 4`): `cargo metadata --locked` ok;
  `cargo check --workspace --all-targets` clean (36 s); `cargo test -p gridcraft-collab-adapter`
  74 passed, 0 failed; `cargo xtask ci` **10/10 steps**, **5798 tests run, 5798 passed, 0 failed,
  5 skipped**, parity 282/296. Behind `--features collab` the UI runs 1905 and the server crate 82.
  Log `/tmp/gc-repin-gate.log` on the host (17:13Z, load 14).
- **The pinned rev's own checks** are deckcraft's on the same rev (same fork branch, ADR-0016 §3):
  `fmt`, `clippy -D warnings` and `cargo test` for `craft-live`/`craft-crdt`/`craft-live-relay` —
  51 passed. GridCraft does not take `craft-live-relay`.
- **Next.** Fold this rev into #8201's branch again if the review round moves it; after
  #8139/#8201 land, re-pin to `storytold`'s merge commit and drop the fork exception.

## 2026-12-13 — the marks a peer's paste leaves in the history are linear

- **The bound §Next 17 named is closed.** `History::mark_touched` asked, for every recorded
  `CellState`, whether the remote set's changed list holds that cell: `recorded × changed`
  comparisons. A set of 32 changed cells or more (`TOUCH_INDEX_MIN`) is now collected into a
  `HashSet` once and each recorded state costs one lookup; below the threshold the scan stays,
  because the common set is one cell and a table for one key costs more. A touched step still
  refuses undo with `CellChanged`, an untouched step still undoes, and an empty history or set
  returns before the table is built. The contract, the relay and the `Texts` surface are untouched.
- **Measured** (`crates/collab-adapter/tests/history_touch.rs`, `CRAFT_BIG_HISTORY=1`; one sheet of
  10 000 × 10, ten pastes of 10 000 cells leave 100 000 recorded states, record 1.8 s): each peer
  set is applied twice on the same document, by the replica holding the history and by a clone of
  the peer that holds it without history, so the difference is the marks alone. A 10 000-cell set
  against 100 000 recorded cells: 515 ms of marks before, 15–27 ms after, next to a 130–170 ms
  document apply; a 100 000-cell paste: 3 052 ms before, 0–21 ms after, next to 364–442 ms. Fifty
  small sets after the paste average 220–258 ms each — the adapter's deliberate whole-workbook
  recalculation, not the marks — and a peer's structural set still clears the history, so the next
  set pays nothing. The case is skipped in a plain `cargo test`, as §74/§75/§90's are.

## 2026-12-13 — a content set recalculates its own group, not the workbook

- **The cost §Next 17 named as next.** `Document::apply_ops` ran `Calc::recalc_all` on every set:
  rebuild the dependency graph from every formula and evaluate every formula. One keystroke
  therefore cost the whole workbook, and the growth was faster than the workbook: a series of
  single-cell text sets measured 18.4 / 47.6 / 121.8 / 279.8 ms per set at 2 500 / 5 000 / 10 000 /
  20 000 rows (the full recalculation alone 21.2 / 57.2 / 142.6 / 302.4 ms), so each doubling of
  the sheet multiplied the per-set cost by 2.3–2.6 — quadratic in the document, not linear.
- **The fix.** The `Calc` graph lives beside the workbook (`Document::calc: Option<Calc>`). A
  content set (`Cell`, `SetPython`, `RestoreCell`, style and picture writes) applies to the copy of
  the workbook and then calls `Calc::cells_changed` for its own cells: the graph is kept, and only
  the written cells and what reads them are evaluated. A structural set still rebuilds and
  evaluates everything (a row insert moves the formulas themselves), as do `apply_snapshot`, the
  block text entry, and the first set of a document that arrived without a calculation — that last
  one is what makes the path safe for a `Replica::new` over a workbook read elsewhere.
- **Measured after** (`crates/collab-adapter/tests/apply_recalc.rs`, `CRAFT_BIG_APPLY=1`, the same
  four sizes and fifty sets each): the first set pays the whole pass (21.3 / 45.8 / 109.0 /
  250.0 ms, unchanged from before), then **0.02–0.03 ms per set at every size** (min 0.02, max
  0.07), next to a 0.00–0.04 ms replica copy. The set costs the set and its dependents; the
  workbook's size no longer enters. A `Calc::rebuild` after a structural set still costs 21–302 ms
  for 10 000–80 000 formulas and is the next superlinear term, now off the typing path.
- **Correctness.** `conformance.rs` gains a case: `A1 → B1 → C1` plus a `SEQUENCE` array anchored
  at `E1` reading `B1`, both replicas built over an uncalculated workbook, twenty content sets with
  every value checked after each, a row insert and a write behind it, and the room's `.xlsx` commit
  reopened as a third opinion — the wholesale recalculation on the way in agrees with the
  incremental path cell for cell. The big workbook agrees too: `CRAFT_BIG_WORKBOOK=1` in the
  adapter and through the socket (`crates/collab-server/tests/it/big_workbook.rs`, LibreOffice
  phase included) both pass, a mass paste now applying in 10–13 ms where §90 recorded 0.4 s.
- **What did not move.** The contract, the pin `83724dbd`, the relay and `.github`. History, undo
  and the text surface keep their semantics; a content set in the workbook's Manual calc mode now
  evaluates only the formulas it wrote (the engine's rule) where the wholesale pass evaluated all.

## 2026-12-13 — a structural set moves the graph instead of rebuilding it

- **The cost §Next 18 named.** A structural set ran `Calc::recalc_all`: resolve every formula into
  the dependency graph, then evaluate every formula. Measured on one sheet of 10 000 rows × 10
  columns with four formula columns (10 000 / 20 000 / 40 000 / 80 000 formulas), the pass costs
  **34 / 64 / 140 / 314 ms** (insert) and **30 / 72 / 146 / 345 ms** (delete) in the same run. A
  profiled `rebuild` splits it: the walk over the formulas ~40 ms, the reverse-index build ~40–56
  ms at 80 000, and the evaluation with its write-back the larger half (~190 ms).
- **The patch.** `Calc::restructure(wb, Edit)` follows the edit the workbook has already taken.
  `Edit::{Lines, SheetAdded, SheetRemoved, SheetMoved}` says where the cells went, and the graph's
  node keys and precedent areas map through `adjust::map_index`/`adjust::map_span` — the very
  functions that rewrote the references — so a moved formula reads exactly the cells its data moved
  to and keeps its value. Only what the move can change is evaluated: a range an insertion spans
  gained lines, a range a deletion overlaps lost cells, a formula whose precedent lines were
  deleted whole has `#REF!` now and is resolved again from the workbook, every dynamic formula is
  re-evaluated, and everything that reads any of them follows. A sheet added at the end moves no
  index, so only the nodes with no precedent at all are resolved again (`=Extra!A1` before `Extra`
  existed had no area and therefore no edge either). A rename recalculates nothing, and
  `Merge`/`Unmerge` — structural for the undo image but moving no cell — ride the content path.
- **Measured after** (`crates/collab-adapter/tests/structural_recalc.rs`, `CRAFT_BIG_STRUCTURE=1`:
  the patch and the wholesale pass timed on the *same* edited workbook, one run):

  | formulas | insert patch | insert whole | delete patch | delete whole |
  |---|---|---|---|---|
  | 10 000 | 15.2 ms | 34.1 ms | 7.7 ms | 30.3 ms |
  | 20 000 | 19.0 ms | 64.3 ms | 18.4 ms | 71.7 ms |
  | 40 000 | 42.0 ms | 139.5 ms | 40.3 ms | 145.7 ms |
  | 80 000 | 104.1 ms | 313.9 ms | 95.3 ms | 344.5 ms |

  2.2× at the smallest workbook and 3.0–3.6× at the largest; the evaluation is gone, and what is
  left is the graph's index build (the moved nodes are re-inserted). An added sheet — no index, no
  cell — costs the edit: **245 ms → 0.8 ms** at 80 000 formulas. The whole apply of an insert at
  80 000 is 236 ms, of which ~130 ms is the reference rewrite every line edit pays, app or room.
- **Correctness.** `calc`'s unit case moves a graph through an insertion, a deletion and an added
  sheet and compares every value with a whole recalculation of the same workbook. `conformance.rs`
  adds `a_structural_set_follows_the_graph_and_the_commit_agrees`: two sheets holding a reference
  below the edit, an absolute one, a total spanning the insertion point, `ROWS` of that range, a
  reference a deletion turns into `#REF!`, an array formula inside the deleted block, a dynamic
  `INDIRECT` whose text no rewrite touches, `=Extra!A1` before and after the sheet exists, a moved
  sheet and a rename — after each set both replicas and the `.xlsx` commit, recalculated on the way
  in, agree on all 800 cells.
- **What did not move.** The contract, the pin `83724dbd`, the relay and `.github`.
  `Calc::recalc_all` stays the safety net: a snapshot, the first set of an uncalculated document, a
  sheet whose spill areas a line edit moved (the model moves cells, not the recorded spill area, so
  that sheet is laid out again whole), a set that both moves and writes, and an image restore.
- **Next.** The patch still builds the reverse index from the moved nodes (≈40–56 ms at 80 000);
  shifting the indexes in place is the next term, and the reference rewrite of a line edit (~130 ms
  at 80 000) is behind it.

## 2026-12-13 — the reverse index shifts with the cells instead of being rebuilt

- **The cost §Next 19 named.** A structural set re-inserted every moved node into a fresh graph:
  `Graph::restructure` took the whole old graph, built a new one and called `Graph::insert` per
  node, which re-derives each formula's index entries (`entries` sorts and dedups the areas), allocates
  a `HashSet` per precedent cell and a fresh interval index per column, sorts each of them and then
  merges. Measured on the same workbook as §94, warming the allocator first, that rebuild cost
  **6.7 / 14.4 / 30.1 / 62.2 ms** (insert) and **6.4 / 15.2 / 30.2 / 60.4 ms** (delete) at
  10 000 / 20 000 / 40 000 / 80 000 formulas — below §94's 104 ms only because that run was the
  first structural pass after a wholesale recalculation and paid fresh pages.
- **The fix.** `Graph::restructure` now takes out only the nodes and index entries of the edited
  sheet (all of them under a sheet map), maps their keys and intervals through the same
  `adjust::map_index`/`map_span` pair that rewrote the references, and puts them back: a precedent
  cell key moves with its cell, a dependent key with its formula, a column key only on a column
  edit, the rows and columns of an interval only on their axis. A node on another sheet that reads
  the edited one keeps its key but moves its areas, and one whose area the patch cannot place is
  taken out and resolved again from the workbook. `Intervals::remap` shifts every
  entry and its payload, drops the dead ones and rebuilds just the segment-tree maxima — the
  sorted order is monotone under a shift, so nothing is re-sorted or re-derived from areas. A
  formula that has to be resolved again (`#REF!`, a deleted sheet) leaves the index and its new
  areas are inserted when the caller resolves it; an index left empty is dropped.
- **Measured after** (`structural_recalc.rs`: the second of two runs on the same graph state, so
  the first-touch pages of the allocator are not counted): **3.0 / 5.7 / 12.1 / 26.5 ms** (insert)
  and **3.0 / 6.2 / 12.5 / 28.9 ms** (delete) against 32.1 / 71.4 / 160.7 / 337.7 ms for the
  wholesale pass on the same edited workbook — 2.1–2.3× the rebuild it replaces, linear in the
  formulas instead of paying a per-node allocation. An added sheet stays at the edit (0.8 ms at
  80 000).
- **Correctness.** Two new `calc` cases: one moves a single-cell, a column and a wide-range
  precedent through an insertion, checks `Graph::dependents` under the new keys, edits a moved
  precedent and a wide-range cell and compares both sheets with a whole recalculation, then
  deletes the lines back and edits again; the other moves a sheet and edits the precedent across
  the move. The §94 conformance case (references, `#REF!`, an array in a deleted block, `INDIRECT`,
  a sheet add/move/rename/remove, the `.xlsx` commit as a third opinion) still agrees cell for cell.
- **What did not move.** The contract, the pin `83724dbd`, the relay and `.github`.
- **Next.** The reference rewrite of a line edit (~130 ms at 80 000) is the term left, and it is
  paid by the app too; then the rest of `TASK.md`'s acceptance gaps.

## 2026-12-13 — the reference rewrite follows the edit instead of walking the sheet

- **The cost §Next 20 named.** Every structural set ran `Workbook::rewrite_refs`, and that walks
  the workbook: each cell's formula is cloned, adjusted and compared, and a changed one is printed
  again. On the §94/§95 workbook that walk cost **14.3 / 36.2 / 58.5 / 121.0 ms** at
  10 000 / 20 000 / 40 000 / 80 000 formulas, the largest term left of a structural set. A moved
  formula must be printed again whatever the caller knows (its text holds its new address), but the
  walk also visits the formulas the edit cannot change.
- **The fix.** `Calc::formulas_reading_from(sheet, axis, at)` answers the half-plane from the
  graph's reverse index: every formula that reads the edited sheet at or past the line, plus every
  dynamic formula (its references are only known while evaluating). The adapter turns that into one
  sorted list per sheet, carries the edited sheet's keys to where the edit moves the cells through
  the same `adjust::map_index`, and calls `Workbook::rewrite_refs_visiting`: the model collects only
  the named cells, walking the store in cell order and taking each hint as it meets it. Names,
  rules, charts, sparklines, PivotTable sources, control links, legacy array ranges and Python
  `xl()` literals are visited as before, and the same `adjust` decides `#REF!` and the array
  ranges.
- **When it does not narrow.** A line inserted over most of the data moves most of the formulas,
  and each moved formula is reprinted at its new address whether or not the graph names it. The
  adapter counts the formulas the line moves with one cheap walk of the edited sheet's tail; when
  that is half of the graph's formulas or more, it skips the graph answer and keeps the wholesale
  rewrite, so the graph walk is never paid for nothing.
- **Measured after** (`structural_recalc.rs`, same workbook and edit as §95; the adapter's own
  plan and rewrite): a line below the data, which reaches no formula, costs
  **1.7 / 8.3 / 9.7 / 21.2 ms** against 14.3 / 36.2 / 58.5 / 121.0 — the reference rewrite is gone
  for an edit that reaches nothing, and what remains is the graph answer and the two model passes
  over cells that hold neither a formula nor Python code. A line through the middle costs
  14.6 / 29.0 / 58.6 / 121.4 ms, on the same wholesale path and unchanged by design: the moved half is the floor, and its reprint
  (printing an expression is ~0.85 µs in this measurement, most of a changed formula's cost) is
  the next term, not the traversal.
- **Correctness.** A `calc` case names exactly the formulas an edit reaches — a range spanning the
  line, an `INDIRECT`, a cross-sheet reader, and none whose references all end above the line — and
  finds the list empty below the data but for the dynamic formula. An adapter case pins the
  wholesale fallback (a line over most of the formulas), the carried keys and the empty list below
  the data. The §94 conformance case (absolute, spanning, `#REF!`, an array in the deleted block,
  `INDIRECT`, a sheet add/move/rename/remove, the `.xlsx` commit as a third opinion) runs through
  the narrowed path and still agrees cell for cell.
- **What did not move.** The contract, the pin `83724dbd`, the relay and `.github`. The app's own
  line commands still use the wholesale rewrite; they pay the same reprint of the moved formulas.
- **Next.** The reprint itself (~0.85 µs a moved formula here): printing only the references the
  edit changes, or keeping a moved formula's text pending until it is read, is the term left; then
  the rest of `TASK.md`'s acceptance gaps.

## 2026-12-14 — the app's line commands take the same plan as the room

- **The gap the last two sections left.** Narrowing a line set reached the room and not the app:
  `home.insertRows`/`home.deleteRows` and their column pair ran `Workbook::rewrite_refs_many`
  over every formula in the workbook.
- **The fix.** `Calc::line_rewrite_plan(wb, sheet, axis, lines)` is the plan both callers take: the
  reach is `Calc::formulas_reading_from` at the highest line the edits name — an edit moves nothing
  above it — and each key is carried through the edits in order with `adjust::map_index`, so a
  cell one of them deletes leaves the list. A single edit and a multi-area delete both fit:
  `Workbook::rewrite_refs_many_visiting` takes the list for several edits, and
  `rewrite_refs_visiting` stays the one-edit form. The engine asks the session's graph before it
  shifts the cells (`cmd/sheet.rs`'s `line_plan`) and keeps the wholesale walk when the session
  holds no document; the adapter's `line_rewrite_plan` is now a call to the same method.
- **Measured** (`crates/engine/tests/it/app_line_rewrite.rs`, `CRAFT_BIG_APP=1`, 10 000 / 20 000 /
  40 000 / 80 000 formulas): the app's rewrite phase is **8.2 / 17.6 / 36.3 / 75.3 ms** mid-line
  against 9.7 / 20.0 / 40.2 / 87.8 wholesale, reading 5 004 / 10 004 / 20 004 / 40 004 formulas
  instead of every one; a line below the data costs 1.9 / 6.0 / 11.8 / 24.3 ms and reads no cell
  formula. The whole command is 45.8 / 101.6 / 226.8 / 626 ms; a mid-line edit really moves half
  the formulas, so the small mid-line gain is the honest one.
- **Correctness.** A `calc` case pins the plan; an engine case runs six commands against the same
  edit through the wholesale walk and a whole recalculation, compares every cell of every sheet
  (text, cached value, array range), reads the `.xlsx` commit back as a third opinion, and counts
  the formulas the rewrite read.
- **What did not move.** The contract, the pin `83724dbd`, the relay and `.github`.
- **The reprint item §Next 20 named is closed.** It is recorded in the 2026-12-13 section above:
  a moved formula's text stays pending until it is read, and the graph names the formulas a line
  changes. Re-measured 2026-12-14 on the current head: 61.3 ms mid-line at 80 000 formulas against
  79.0 wholesale, with the pending text read out adding 72.6 ms — the work the rewrite no longer
  pays eagerly (the 121 ms the earlier measurement named). No code changed for this pass.
- **Next.** The app's structural recalculation: the command spends ~300 of its 626 ms at 80 000
  formulas in `Calc::recalc_all` after a line edit, where the adapter patches the graph
  (`Calc::restructure`, §94–§95). That is the largest term left on the app's path; then the rest of
  `TASK.md`'s acceptance gaps.

## 2026-12-14 — a line edit's recalculation takes the same patch as the room

- **The gap the last section left.** The app's line commands narrowed their reference rewrite and
  then ran `Calc::recalc_all`: the graph was resolved again from every formula, 345.7–469.8 ms at
  80 000 formulas — the largest term of the command — while the adapter applied
  `Calc::restructure` here since §94–§95.
- **The fix.** `cmd::commit` hands the structural edits a command recorded (`Ctx::edits`, the same
  list macros read) to `Calc::restructure`; the graph's keys and precedent areas move with the cells
  and the rewritten references, and only what the line can change is calculated. `recalc_all` stays
  the safety net: no edit or several (a multi-area delete, a copied block), a cut-move or a cell
  shift, a sheet whose spill areas a line edit would move, and a table header rename
  (`sync_headers` forces the whole pass, since the renamed structured references change formula
  text outside the edit).
- **Measured** (`crates/engine/tests/it/app_line_rewrite.rs`, `CRAFT_BIG_APP=1`, 10 000 / 20 000 /
  40 000 / 80 000 formulas): the command end to end is **19.5 / 45.6 / 94.3 / 190.3 ms** against
  42.5 / 101.6 / 220.5 / 438.6 for the same edit through the wholesale walk and a whole
  recalculation; the whole recalculation alone, which the command no longer pays, is
  31.2 / 74.2 / 161.2 / 345.7 ms. The narrowed rewrite phase is unchanged (7.8 / 15.9 / 34.1 /
  69.3 ms mid-line against 8.3 / 17.7 / 37.0 / 86.2), and the adapter's numbers hold
  (`structural_recalc.rs`: insert patch 2.5 / 4.9 / 10.7 / 28.3 ms against
  24.6 / 58.3 / 137.2 / 304.5 whole; delete 2.4 / 5.0 / 11.1 / 24.2 against
  25.4 / 56.4 / 139.6 / 329.8).
- **Correctness.** A new engine case runs six line commands on a spill-free sheet and asserts the
  document is the wholesale walk's cell for cell, with fewer formulas evaluated than the sheet
  holds; the same workbook with its dynamic array falls back to the wholesale pass and agrees. The
  conformance case (the `.xlsx` commit as a third opinion), the §94 conformance case and the
  sequence fuzz stay green.
- **What did not move.** The contract, the pin `83724dbd`, the relay and `.github`. The multi-area
  delete and the move-columns command keep the wholesale pass; extending the patch to them is the
  next step there if the measurements ask for it.
- **Next.** The rest of `TASK.md`'s acceptance gaps; the external item is the re-pin on the merged
  `craft-libs` (#8139/#8201 still open).

## 2026-12-14 — a multi-area delete and a column move follow the graph

- **The gap the last section named.** A commit that recorded several line edits (a multi-area
  delete) or `sheet.moveColumns`' three steps kept `Calc::recalc_all`: the patch took one edit.
- **The fix.** `Edit` grew `LineAreas` (the areas in the order the command applied them, each read
  in the coordinates the area before it left) and `MoveColumns` (a block of columns laid down at
  `to`, the permutation the insert-move-delete triple nets out to). The graph's `Shift::Lines`
  carries the area list through the same `map_index`/`map_span` `adjust` rewrites references with;
  `Shift::Block` maps keys by the permutation and an area only where it sits wholly inside the
  block, the columns the block displaced, or outside the window — one crossing an edge is resolved
  again from the workbook. The engine recognises the recorded edits (`cmd::calc_edit`): one insert,
  any set of deletes on one sheet and axis, or the triple. Everything else keeps the wholesale
  pass, which is still the safety net.
- **Measured** (`crates/engine/tests/it/app_line_rewrite.rs`, `CRAFT_BIG_APP=1`; 10 000 / 20 000 /
  40 000 / 80 000 formulas, command end to end against the wholesale walk and a whole
  recalculation): the multi-area delete is **25.3 / 49.1 / 106.4 / 209.3 ms** against
  48.3 / 105.6 / 260.5 / 498.6 (the whole recalculation alone 32.5 / 70.3 / 152.1 / 317.4); the
  column move is **48.4 / 103.5 / 214.6 / 430.2 ms** against 60.9 / 128.0 / 309.5 / 592.7 (the
  recalculation alone 31.6 / 69.4 / 169.6 / 332.3). Neither evaluates one formula on that sheet
  (0 of its formulas): every reference follows its data.
- **Correctness.** A `calc` case moves the graph through two deleted areas and a column block and
  agrees with a whole recalculation; an engine case runs `home.deleteRows "3:3,7:8"` and
  `sheet.moveColumns B:C before 4` against the wholesale path cell for cell, reads the `.xlsx`
  commit back as a third opinion and counts fewer formulas evaluated than the sheet holds. The §94
  conformance case and the sequence fuzz stay green.
- **What did not move.** The contract, the pin `83724dbd`, the relay and `.github`. The column
  move's own rewrite still walks every formula three times, one per step: that is its next term.
- **Next.** The column move's narrowed rewrite; then the rest of `TASK.md`'s acceptance gaps; the
  external item is the re-pin on the merged `craft-libs` (#8139/#8201 still open).

## 2026-12-14 — a column move's rewrite is one pass, not three

- **The term the last section named.** `sheet.moveColumns` made room, moved the block and closed
  the hole, and rewrote every formula after each step: three walks of the sheet.
- **The fix.** `adjust::Edit::MoveColumns { from, count, before }` is the command's net, and one
  adjustment applies the same make-room/move/close steps in order, so the text is the triple's.
  `Calc::column_move_plan` names the formulas the block can change — those reading the block or
  the columns it displaces, plus every dynamic formula — carried through the block's permutation;
  the command records one edit and rewrites once through the plan, and `Calc::restructure` follows
  the recorded `Edit::MoveColumns` as before.
- **Measured** (`crates/engine/tests/it/app_line_rewrite.rs`, `CRAFT_BIG_APP=1`; 10 000 / 20 000 /
  40 000 / 80 000 formulas, command end to end against the wholesale walk and a whole
  recalculation): the column move **39.3 / 78.2 / 165.2 / 338.9 ms** against
  66.2 / 143.6 / 322.6 / 717.6 (the previous three-pass command 48.4 / 103.5 / 214.6 / 430.2);
  the rewrite read 7 500 / 15 000 / 30 000 / 60 000 formulas, one pass over three quarters of
  them.
- **Correctness.** The conformance case (`sheet.moveColumns B:C before 4` against the wholesale
  triple, the `.xlsx` commit as a third opinion) stays green; a new `calc` case holds the plan, the
  column-move rule cases pass with the composed edit, and `adjust_oracle` checks `MoveColumns`
  against the previous implementation's three steps for every reference shape.
- **What did not move.** The contract, the pin `83724dbd`, the relay and `.github`.
- **Next.** The rest of `TASK.md`'s acceptance gaps; the external item is the re-pin on the merged
  `craft-libs` (#8139/#8201 still open).

## 2026-12-14 — the acceptance list's adapter half is held by conformance cases

- **The gap.** TASK §2's one-cell conflict, §8's "two or three clients edit different cells" and
  §6's "styles, formulas, tables, charts, pivot and print settings survive the commit" were shown
  by the model's rounds and the big-workbook run, but no adapter conformance case named them, so a
  later change could move the rule without a red test.
- **The cases** (`crates/collab-adapter/tests/conformance.rs`, 70 → 74): three clients edit
  different cells and converge on values and formulas; two editors writing one cell keep the
  ordered last write and the earlier author's undo is refused (`CellChanged`); a commit of a rich
  workbook (a bold cell, a table, a chart, a pivot, a conditional format, a list validation and
  print area/orientation/header) reads back through `Replica::commit` → `Replica::from_commit`
  with every feature intact; one cell's change set is one operation, under 4 KiB and far smaller
  than the commit of the 2 500-cell book it belongs to.
- **The drift.** `origin/main` `4e8fe95d → e181aadc` (42 commits over three merges) merged clean;
  `.github` did not change.
- **What did not move.** The contract, the pin `83724dbd`, the relay and `.github`.
- **Next.** The app-side tail the measurements named (`sheet.moveColumns` 336 ms at 80 000, the
  line command 195 ms); then the external re-pin on the merged `craft-libs` (#8139/#8201).
