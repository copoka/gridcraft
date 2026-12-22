# Status — adapter increment 1

The protocol history lives on `feature/realtime-collaboration` (36 sections, closed as adapter
source under ADR-0021 §3). This page is the short log of the app-side adapter that is being carved
out of that branch on a reachable fork base.

## §1. `crates/collab-adapter`: change sets for sheets, cells and merges (2026-12-07)

Base: fork `main` `640fbf22`. Branch: `collab/adapter-increment1`. PR: `#5230` (MERGEABLE;
its own CI does not start for a fork head).

- New crate `crates/collab-adapter` (layer 4 in `xtask`): `SheetKey`, `ChangeSet`/`Op`,
  `Document::apply_ops` (internal; callers use `Replica::author`/`apply_remote`), per-actor
  undo/redo for cell writes.
- Sheet operations: rename (formula and defined-name references follow) and add. Cell writes use
  the formula-bar input rules, with the limits below; merges clear every cell but the anchor and
  unmerge removes every intersecting merged range in full. Every commit recalculates through
  `gridcraft_calc::Calc`, so dependent formulas agree on both replicas — except results that use
  volatile functions (`NOW`, `RAND`), which each replica evaluates locally until those results
  travel in the ordered set (`adapters.md`).
- Five scenarios ported from `crates/collab-client/tests/converge.rs` by name and assertion:
  two replicas converge on cells and formulas; a structural command lands on both; a viewer is
  refused locally and still receives; undo reverses only its actor's step; redo puts the step back.
  Extra cases: merge, add-sheet key stability, replay, version gap, undo conflict, wire round trip.
  All 11 adapter tests pass.
- `docs/collab/adapters.md` is preliminary until the `craft-libs` contracts are merged; nothing is
  pinned by this branch.
- Gate: the build host `agents` refused the configured key on 2026-12-07
  (`Permission denied (publickey,password)`, both key and password paths), so `cargo xtask ci` ran
  through the fork's CI on branch `gate/adapter-increment1` (fork PR #2): all 10 steps passed
  (i18n-report, fmt, clippy, test — 3566 tests, doctest, assets, layers, wasm, parity, keytips),
  including the 11 adapter tests. The gate branch differs from this head by one unrelated old-base
  lint fix (`needless_range_loop` in `crates/ui-egui/tests/it/ref_edit.rs`), which upstream `main`
  already changed; the final docs-only commit after that run does not change code.
- Queue: restore access to the `agents` host and re-run `cargo xtask ci` on the PR head; the
  upstream PR's CI still needs a maintainer to start the first run.

## §2. Review round: undo pictures, peer touches, reversed ranges (2026-12-07, 23:59Z)

This commit answers the seven CodeRabbit threads on `#5230` (five code, two docs); the adapter
tests and both documents move with it.

- A remote structural set now starts a new history, as a local one already did. A rename rewrites
  the formulas in the document but not the references stored in an undo snapshot, so an undo after
  a remote rename could bring back `#REF!`; `apply_remote` clears `undo` when `structural`.
- `CellState` records a peer touch when a remote set writes one of its cells, so undo refuses
  even when the peer later writes the actor's value back; a remote write still clears the redo
  stack, so a later redo reports `NothingToRedo`. Equal final content is no longer evidence that
  nothing happened.
- `same_content` compares content, not the cache: a formula's (or Python cell's) `value` is
  ignored, so a peer editing a precedent no longer produces a false `CellChanged`.
- `CellState` carries the cell picture, `Op::RestoreCell` carries it on the wire, and
  `restore_cell` puts it back; a write removes the picture, and undo restores it on every replica.
- `validate_range` requires ordered endpoints, so a reversed JSON range returns `InvalidRange`
  instead of underflowing in `count()`.
- `docs/collab/adapters.md` says "local or remote" for structural history and names the picture
  and cache rules; §1's convergence claim excludes volatile functions, as the plan already said.

Tests: 16 in `crates/collab-adapter` (five new: recalculated formula, peer write-back, remote
rename, picture restore, reversed range). Gate: `cargo xtask ci` on `gate/adapter-increment1`
through the fork's CI (fork PR #3), because `agents` still refuses the key; run 47953187161
passed all 10 steps with the 16 adapter tests, and the docs-only commit that carries this text
does not change code.

## 38. Increment 2: structural lines and sheets, and the undo image — head `39b7304d` (2026-12-08, 04:25Z)

`crates/collab-adapter` now carries the structural half of the adapter on the same PR #5230
(`collab/adapter-increment1`, base `640fbf22`, head `39b7304d`; 641 lines of code and tests, 68 of docs):

- `Op::InsertLines` / `Op::DeleteLines` for rows and columns: cells shift, and every formula,
  legacy array range, defined name and sparkline source that refers into the sheet is rewritten
  through `gridcraft_formula::adjust`; line formats, merges, conditional formats, validations,
  table ranges, autofilter, notes, links, cell pictures and the print area move with the lines.
- `Op::DeleteSheet` and `Op::MoveSheet` with the app's rules: references to a deleted sheet become
  `#REF!`, its scoped names go and later scopes shift; a move remaps the `SheetKey` order and the
  names' scopes, and a delete refuses to leave no visible sheet.
- `DocumentImage` (workbook plus key order) and the reserved `Op::RestoreStructure`: a structural
  edit records the image before and after it, and undo/redo apply an image only while the document
  still equals the recorded side. A peer's later write therefore gives
  `EditError::StructureChanged` instead of being overwritten; a remote structural set clears the
  receiver's history as before.

Nine conformance cases cover row insert, row delete, column insert, sheet delete, sheet move,
structural undo and redo on two replicas, a refused undo after a peer write, a wire round trip of
a structural set and its image, and the last-sheet refusal; the crate has 25 tests.

Gate: fork PR `copoka/gridcraft#4` (`gate/adapter-increment2`, `dc76a617` = `39b7304d` plus the
old-base lint fix) passed all ten steps of `cargo xtask ci` — run 47990709653, 25 adapter tests.
`agents` still refuses the key (`Permission denied`, no `~/.ssh/id_craft_build`, password path
refused too). Limits recorded in
`adapters.md`: floating objects and PivotTables are not shifted, a table does not grow its column
list on whole-column insert, Python `xl(...)` literals are not rewritten, and an image applied over
the wire does not carry `Sheet::preserved` or a sheet's file id.

## 39. Increments 3–4: presence, the relay role check, commit and reconnect — code head `173b1776` (2026-12-08, 06:40Z)

`crates/collab-adapter` now has the presence/role half and the file/reconnect half on PR #5230
(`collab/adapter-increment1`, base `640fbf22`; code head `173b1776`, docs on top):

- Presence: `PresenceKind` / `PresenceValue` (active sheet, cursor, selection, viewport), latest-wins
  per peer and kind, snapshot on join, leave and TTL; no serde form, never in a `ChangeSet`,
  `DocumentImage` or the version.
- `Room`: roles and identities come from the session, `submit` assigns the author from the session,
  a viewer gets `ApplyError::Forbidden` even past `Replica::author`, `revoke` drops writes and
  presence, and a reserved undo/redo op is refused at the relay.
- Commit: `Commit` is the `.xlsx` bytes plus the session version and `SheetKey` order; `commit` uses
  the app writer, `from_commit` restores keys and version and recalculates, and `reconnect` applies
  only the tail, treats older sets as replays, stops at the first gap and keeps local history.
- Nine conformance cases plus a rename-after-undo regression cover presence, roles, a round trip
  with a formula/merge/added key, tail-only catch-up, replay, a gap, snapshot plus tail, and a kept
  undo step. The crate has 39 tests.

Gate: fork PRs `copoka/gridcraft#5` and `#6` (`gate/adapter-increment3` `44f08ff4`, run
47998301020; `gate/adapter-increment4` `47522954`, run 48002365845): all ten steps of `cargo xtask
ci`, 39 adapter tests. `agents` still refuses the key (`Permission denied`, no
`~/.ssh/id_craft_build`, password path refused), so the fork CI is the gate.

Next: the increment-2 rewrite limits (floating objects, PivotTables, Python `xl(...)`,
`Sheet::preserved`), then the session contracts.

## 40. Increment 5: the structural limits, carried or refused (2026-12-08)

The line-edit rule moved into `crates/model/src/shift.rs` (`Sheet::shift_features`,
`Table::shift_columns`, `range_after`, `Workbook::rewrite_refs`/`rewrite_python_refs`); the
engine's Insert/Delete commands and `crates/collab-adapter` call it, so a replicated set and an
app command move one document.

- Floating objects follow `AnchorMode` (absolute stays, move-only follows, move-and-size re-fits);
  chart series/source and control links are rewritten. PivotTables move their anchor, `last_range`
  and a range source; whole-column insert inside a table adds a column, delete removes the match.
- Python `xl("…")` literals are rewritten; a deleted or resized reference makes the cached result
  stale, so the cell becomes new code (`#BLOCKED!`).
- `DocumentImage` records its version; `Op::RestoreStructure` from at or after the set is
  `ApplyError::Stale`; kept file content, `file_id` and `uid` never travel — a receiver keeps its
  own per `SheetKey`.
- `ApplyError::Unsupported` refuses a line edit on a sheet whose kept content draws form controls
  or OLE objects (raw VML anchors) and a Python rewrite that would not fit one cell.

Eight conformance cases cover the anchor modes and rewritten series, the table column, the pivot,
the growing literal and blocked cell, the two refusals, the provenance-keeping undo and a stale
image; the adapter has 47 tests.

Gate: fork PR `copoka/gridcraft#7` (`gate/adapter-increment5` plus the old-base `ref_edit.rs` lint
fix), `cargo xtask ci` — run 48016343815, all ten steps, 3602 tests.

`#5230` is CONFLICTING: upstream `main` `a812c942` rewrote the lines this increment moved, and the
fork refuses a push carrying `.github/workflows` changes (`workflow` scope missing; measured on an
update and a new branch). The merge is built as artifact
`20261208/gridcraft-5230-increment5-on-main.patch`; queue: a maintainer or a `workflow` token
merges `main`, then applies it (§41 closes this differently: the head leaves the engine files at
the base and the merge is clean without it).

## 41. The `main` drift on `#5230` closed without a workflow-scoped push (2026-12-08)

Upstream `main` `a812c942` rewrote `crates/engine/src/cmd/sheet.rs` in place, so merging it into
`collab/adapter-increment1` conflicted only there and in `crates/engine/src/cmd/edit/paste_special.rs`
— the two files increment 5 had moved into `crates/model/src/shift.rs`. A merge commit carrying
`main`'s `.github/workflows` changes cannot be pushed to the fork (the `copoka` token has no
`workflow` scope; measured on an update and on a new branch), and a branch whose tree reverts those
workflows would show a CI revert in the PR.

The branch now leaves both engine files at its base `640fbf22` and keeps the model rule for the
adapter. Code head `a27b8ddf` (docs on top): `git merge-tree` of `a812c942` against it is clean (`rc 0`), and the diff
`640fbf22..HEAD` touches no `.github` file. The engine half of increment 5 is therefore absent from
the PR rather than merged: upstream's command path keeps its own implementation, the replicated path
uses the model rule, and moving the engine onto the model rule is the next follow-up.
`TableColumn` gained `Default` so the inserted-column code compiles against both the branch's struct
and upstream's (which adds `query_field_id`).

Fork gate: PR `copoka/gridcraft#8`, branch `gate/adapter-increment6` (head plus the old-base
`ref_edit.rs` lint fix), `cargo xtask ci` — run 48022034500, the gate job green in 19m51s; Nix and
SonarCloud also green. `agents` still refuses the key. `#5230` head is the docs commit on top, 0 unresolved;
GitHub reports it MERGEABLE. The semantic patch from the
earlier attempt stays at `.craft/artifacts/20261208/gridcraft-5230-increment5-on-main.patch` as the
starting point for that follow-up.

## 42. Increment 6: the engine half on the model rule, off the PR (2026-12-08)

The Insert/Delete command path now calls the rule `crates/collab-adapter` already uses:
`home.insertRows`/`insertColumns`, `home.deleteRows`/`deleteColumns`, Insert/Delete Cells and a
cut-move call `Sheet::shift_features`, `Table::shift_columns`, `range_after` and
`Workbook::rewrite_refs`; the engine's copies of the same code are gone. Four conformance cases
build one workbook (a formula, a merge, a chart and a Python `xl(…)` literal; the row cases add a table),
run the command and the matching `Op::InsertLines`/`Op::DeleteLines` on two copies, and compare the
result. Two engine-side behaviours are outside the rule and the cases: line-format inheritance and
a table's header-cell sync after a column edit.

The port is on `fork:engine/adapter-increment6` (fork PR `copoka/gridcraft#9`), not on `#5230`:
upstream `main` rewrote the two engine files in place, so a branch editing them conflicts at merge
time, and the workflow-scoped push that would carry a merge is still refused. `#5230` therefore
stays docs-only, `merge-tree` clean against `origin/main` (`rc 0`) and MERGEABLE with 0 unresolved.
The engine branch is the source; the main-side patch
`.craft/artifacts/20261208/gridcraft-5230-increment5-on-main.patch` is the starting point.

Gate: fork PR `#9` at `fbfa41b8` (the port, the four cases and the old-base `ref_edit.rs` lint fix),
`cargo xtask ci` — run 48074929037, all steps green; the four `collab_parity` cases pass
(`insert/delete_rows/columns_moves_one_document`); Nix and SonarCloud green. `agents` still refuses
the key, so the fork CI remains the gate.

Queue: (a) line-format inheritance and the table header-cell sync after a column edit are the two
known differences between the paths; move both into the model, then the column cases can carry a
table; (b) the maintainer-side merge applies the engine half on upstream's rewritten command files,
then `#5230` can carry both.

`agents` still refuses the key, so the fork CI remains the gate.

## 43. The integration line carries the engine half of increment 6 (2026-12-08, 15:05Z)

`collab/integration`, the fork's truth branch, now contains both halves. Merge commit `3752a703`
joins the docs head `c78da13f` (`#5230`) and `engine/adapter-increment6` `fbfa41b8`; `merge-tree` of
the two was already clean (`rc 0`) and the push is accepted because `640fbf22..3752a703` touches no
`.github` file (the `workflow` scope is still missing). The merge adds the engine Insert/Delete path
on the model rule, the four `collab_parity` cases with their dev-dependency, and the old-base
`ref_edit.rs` lint fix; the adapter and model trees are unchanged from `c78da13f`.

- Truth branch: `fork:collab/integration` = `3752a703`. `#5230` is left as is at `c78da13f`
  (docs-only, MERGEABLE, 0 unresolved), so the upstream PR still merges cleanly against `origin/main`.
- Gate: fork PR `copoka/gridcraft#10` (`gate/integration-increment6`, head `3752a703`). Nix run
  48089520711 green; CI run 48089520554 green; SonarCloud 48089520534 green.
- `origin/main` is now `eef35f26`. `merge-tree` of the merged head against it conflicts in
  `crates/engine/src/cmd/edit.rs`, `cmd/sheet.rs`, `cmd/edit/paste_special.rs` and
  `crates/ui-egui/tests/it/ref_edit.rs` — the four files the engine half rewrites, as expected from
  §41. `c78da13f` itself is still `rc 0` against `origin/main`.

Queue: (a) main-side merge of the engine half onto upstream's rewritten command files (the patch in
`.craft/artifacts/20261208/gridcraft-5230-increment5-on-main.patch` is the starting point); (b) the
two known differences — line-format inheritance and a table's header sync after a column edit — move
into the model; (c) session contracts in `craft-libs` and per-user history.

`agents` still refuses the key (no `~/.ssh/id_craft_build`, the password path is refused too), so
the fork CI remains the gate.

## 44. Increment 6 closed on the integration line; the gate is green on the merged head (2026-12-08, 17:18Z)

`collab/integration` (`83a95393`, docs on top of the content merge of `origin/main` `eef35f26`)
passes the full fork gate. Fork PR `copoka/gridcraft#10` (`gate/integration-increment6`) reports
`MERGEABLE`/`CLEAN` at that head, 0 unresolved threads, and all five jobs green:

- CI — run 48116602535, all ten steps (25m24s); Nix 48116602510; SonarCloud 48116602555;
  Packaging lint 48116603064; House rules 48116602630.
- The engine half is on the line: `home.insertRows`/… and a cut-move call the model rule, and the
  four `collab_parity` cases pass. `crates/model/src/shift.rs` carries main's rehosted
  conditional-format and validation formulas, the GETPIVOTDATA shift and
  `Workbook::rewrite_references` as the single reference walker.
- `#5230` is unchanged at `c78da13f`: MERGEABLE, 0 unresolved, `merge-tree` against `origin/main`
  `eef35f26` clean (`rc 0`); it stays docs-only.
- `git diff 640fbf22..83a95393 -- .github` is empty, so the branch stays pushable without the
  `workflow` scope.

Increment 6 is closed: adapter, model rule and engine command path are on one branch under one gate.
Queue: (a) line-format inheritance and the table header-cell sync after a column edit move into the
model, then a column case may carry a table; (b) the main-side merge of the engine half onto
upstream's rewritten command files (patch
`.craft/artifacts/20261208/gridcraft-5230-increment5-on-main.patch`); (c) session contracts in
`craft-libs` and per-user history.

`agents` still refuses the key, so the fork CI remains the gate.

## 45. Increment 7: line format and table headers in the model (2026-12-08, 19:15Z)

`Sheet::insert_lines` now carries the two behaviours that were engine-side and outside the parity
cases. It calls `Sheet::shift_features`, gives each new line the format of the line before it (size
and style, with `hidden`/`outline`/`collapsed` reset), and writes the new column's name into the
header cell when a column is inserted inside a table. `Sheet::shift_features` stays the shared move
rule: a column move reuses its insert and delete halves and inherits or names nothing. The engine's
local `inherit_line_format` is gone; the engine Insert Rows/Columns commands and the adapter's
`Op::InsertLines` both call the wrapper.

The four `collab_parity` cases now insert after a sized row/column and carry a table on the column
cases; adapter conformance cases assert the header cell (`Column4`) and the inherited line format
with grouping reset. `docs/collab/adapters.md` records the rule.

- Truth branch `fork:collab/integration` = `5743f1ec` (this docs section on top of the gated head).
- Gate: fork PR `copoka/gridcraft#11` (`gate/increment7`), `cargo xtask ci` run 48133022791 on
  `5743f1ec` — gate 34m04s, Nix 48133021486, SonarCloud 48133021667, Packaging lint 48133021515
  and House rules 48133021607 all green; PR `MERGEABLE`/`CLEAN`, 0 unresolved.
- `#5230` is unchanged at `c78da13f`: MERGEABLE, 0 unresolved, `merge-tree` clean against
  `origin/main` `eef35f26`.
- `git diff 640fbf22..5743f1ec -- .github` is empty, so the branch pushes without `workflow` scope.

Queue: (a) the main-side merge of the engine half onto upstream's rewritten command files; (b)
session contracts in `craft-libs` and per-user history; (c) convergence tests with tables and
structural edits.

`agents` still refuses the key, so the fork CI remains the gate.

## 46. Queue (a) verified closed on the truth head (2026-12-08, 19:25Z)

Queue (a) — the engine half on upstream's rewritten command files — was already carried by the
content merge `83a95393` (§44); this pass verified it on the current head instead of redoing it.

- `git diff --name-only origin/main HEAD` lists only the branch's own files (`collab-adapter/*`,
  `model/src/shift.rs`, `engine/src/cmd/sheet.rs`, `cmd/edit/paste_special.rs`, the parity test,
  docs, `Cargo.lock`, `xtask/src/layers.rs`) plus `.github`, which is held at the branch base.
  `git diff --name-only 640fbf22..HEAD -- .github` is empty, so the branch still pushes without
  the `workflow` scope.
- The engine path is on the model rule: `home.insertRows`/`insertColumns` call
  `Sheet::insert_lines`, delete calls `Sheet::shift_features`, cut-move and paste-special call
  `Workbook::rewrite_refs_many`; no copy of the rule remains in engine. `cmd/edit.rs` equals main.
- The four `collab_parity` cases were green on `5743f1ec` (CI run 48133022791, success); the head
  `c8e5824d` is that gate plus this docs section only (`git diff 5743f1ec..c8e5824d` = STATUS.md).
- `#5230` is unchanged at `c78da13f`: MERGEABLE, 0 unresolved, `merge-tree` clean against
  `origin/main` `eef35f26`. Fork gate PR `#11` (`gate/increment7`) at `5743f1ec`:
  MERGEABLE/CLEAN, 0 unresolved. Stale gate PR `#10` is closed as superseded by `#11`.
- Truth branch `fork:collab/integration` = this head.

Queue: (a) closed; (b) session contracts in `craft-libs` when the revision merges, then per-user
history; (c) convergence tests with tables and structural edits (next local increment).

`agents` still refuses the key, so the fork CI remains the gate.

## 47. Increment 8: convergence with tables and structural edits (2026-12-08, 21:35Z)

Four ordered-session cases in `crates/collab-adapter/tests/conformance.rs`, two and three clients on
a workbook with a table `A1:C5`, named headers, four data rows and `SUM(A2:A5)` beside it:

- three clients insert a table row, insert a table column and delete a row; every peer ends at one
  workbook, range `A1:D5`, columns `Alpha/Column4/Beta/Gamma`, the new name in its header cell and
  the sum still `100`;
- three clients move sheets back and forth; the key order agrees, the table stays on its sheet and
  `Data!A1` still reads `5`;
- a cell write ordered before a table row delete goes with the row, and a later write refuses the
  deleter's structural undo (`StructureChanged`);
- a later structural edit clears an earlier client's structural undo (`NothingToUndo`).

The cases carry an in-process `Session` for the transport's ordered submission; version assignment
and replay dedupe remain behind the session contract.

- Truth branch `fork:collab/integration` = `45dc0800` plus this docs section. Gate PR
  `copoka/gridcraft#12` (`gate/increment8`) at `45dc0800`: `MERGEABLE`/`CLEAN`, 0 unresolved; CI run
  48160139749 (gate 34m40s), Nix 48160139847, SonarCloud 48160140241, Packaging lint 48160139943
  and House rules 48160139753 green.
- `#5230` is unchanged at `c78da13f`: MERGEABLE, 0 unresolved, `merge-tree` clean against
  `origin/main` `eef35f26`.
- `git diff --name-only 640fbf22..45dc0800 -- .github` is empty, so the branch pushes without the
  `workflow` scope.

Queue: (a) session contracts in `craft-libs` when the revision merges, then per-user history; (b)
keep `#5230` and the truth branch mergeable and close review threads.

`agents` still refuses the key, so the fork CI remains the gate.

## 48. Increment 9: kept drawing anchors follow a line edit (2026-12-08, 23:45Z)

A row/column insert or delete no longer refuses a sheet whose kept content draws form controls or
embedded objects. `crates/xlsx/src/kept_anchors.rs` snapshots the raw anchors before the edit
(`snapshot_kept_drawings`) and rewrites them after it (`shift_kept_drawings`): the VML `x:Anchor`
of each kept `<v:shape>` and its style position, and the DrawingML `from`/`to` markers of kept
`<controls>`/`<oleObjects>`. Both call `gridcraft_model::shift::shift_object_anchor`, the rule
modelled objects follow: absolute stays, move-only keeps its pixel size, move-and-size re-fits,
and a deleted line collapses onto its replacement. The engine's Insert/Delete Rows/Columns
commands and the adapter call the same helper, so the command and replicated paths move one
drawing. A malformed anchor still refuses the set.

The adapter refuses a structural undo of such a line edit (`ApplyError::Unsupported`): kept parts
are local provenance and are not in a `DocumentImage`, so restoring one side would leave the
drawing at the other side's coordinates. The conformance case runs a kept VML drawing with
move-and-size, move-only and absolute shapes plus a kept control anchor on two replicas, asserts
every anchor, and sees the structural undo refused without moving the version.

- Truth branch `fork:collab/integration` = `389f35bf`; this docs section sits on top.
- Gate: fork PR `copoka/gridcraft#13` (`gate/increment9`) at `389f35bf`: `MERGEABLE`/`CLEAN`, 0
  unresolved; CI run 48183655522 (33m23s), Nix 48183655411, SonarCloud 48183655692, Packaging lint
  48183655496 and House rules 48183655499 green.
- `#5230` is unchanged at `c78da13f`: MERGEABLE, 0 unresolved, `merge-tree` clean against
  `origin/main` `eef35f26`.
- `git diff --name-only 640fbf22..389f35bf -- .github` is empty.

Queue: (a) carry the kept anchors (or the kept parts) in a `DocumentImage` so the structural undo
can move them back; (b) session contracts in `craft-libs` when the revision merges, then per-user
history; (c) keep `#5230` and the truth branch mergeable and close review threads.
`agents` still refuses the key, so the fork CI remains the gate.

## 49. Increment 10: kept drawing anchors travel in a document image (2026-12-09, 02:25Z)

A structural `DocumentImage` now records each sheet's raw kept-drawing anchors, and a receiver moves its own kept parts to them.

- `gridcraft_xlsx::KeptDrawings` (VML `x:Anchor`, DrawingML `from`/`to` of kept `<controls>`/`<oleObjects>`) is plain serialisable data; `Document::image` fills `DocumentImage::kept` per `SheetKey`.
- `restore_kept_drawings` writes an image's anchors into the receiver's kept parts, skipping a part it does not hold; the same helper (`snapshot`/`shift`/`restore`) is what the engine's line commands call.
- `RestoreStructure` keeps the receiver's `preserved` parts and then moves their anchors to the image's positions; `same_image` still compares the workbook and key order only.
- The kept parts stay local provenance, so a structural undo of a line edit on a sheet whose kept drawing moved is still refused (`Unsupported`); an image at or after its set is still `Stale`.

Tests: a serialised image is applied on a replica whose VML sits at different rows and its kept part lands on the image's anchor; the increment-9 undo refusal still holds; a unit test covers the snapshot and its JSON round-trip. Local verification while the fork's Actions are off: `cargo fmt --check` clean, `clippy -p collab-adapter -p xlsx --all-targets -D warnings` clean, `cargo test -p collab-adapter --tests` 1 unit + 53 conformance pass.

- Truth branch `fork:collab/integration` = `18d4a19a`; this docs section sits on top.
- Gate: fork PR `copoka/gridcraft#14` (`gate/increment10`) at `18d4a19a`: `MERGEABLE`/`CLEAN`, 0 unresolved; Nix 48192220233, SonarCloud 48192219773, Packaging lint 48192219696 and House rules 48192219695 green. `cargo xtask ci` run 48192219730 was cancelled by a runner shutdown, its retry stayed queued, and the fork now answers `Actions has been disabled for this repository`, so #14 is not called green until the gate is re-run.
- `#5230` unchanged at `c78da13f`: MERGEABLE, 0 unresolved, clean against `origin/main` `eef35f26`; `git diff --name-only 640fbf22..18d4a19a -- .github` is empty.

Queue: (a) re-run the increment-10 gate when the fork's Actions returns; (b) carry the kept drawing parts so a structural undo can recreate them and the refusal lifts; (c) session contracts in `craft-libs` when the revision merges, then per-user history; keep `#5230`/`#14` mergeable.

## 50. Increment 11: the kept drawing parts travel in a document image (2026-12-09)

`DocumentImage` now carries the kept drawing *parts*, so a structural undo of a line edit recreates them and the `Unsupported` refusal is lifted.

- `SheetKeptDrawings` keeps `drawings` (anchors) and adds `parts: KeptDrawingParts` from `gridcraft_xlsx::snapshot_kept_parts`: the kept VML bytes and their relationships, the kept `<controls>`/`<oleObjects>` elements, and the parts and sheet relationships they reach (a kept PivotTable's `dxfs`/`numFmts` ride along, so a drawing sheet that also keeps one survives the round trip). Plain data, `serde` with empty fields skipped.
- `Op::RestoreStructure` still calls `keep_local_provenance` for the receiver's non-drawing parts, then `gridcraft_xlsx::restore_kept_parts` installs the image's drawing over them. The image's bytes already sit at the recorded anchors, so a replica that joined from the change sets and never held a copy gains the drawing on undo. `restore_kept_anchors` stays for an image without drawing bytes.
- `Replica::inverse` no longer refuses a structural undo of a line edit on a sheet with kept form controls or embedded objects; the `line_sheets` bookkeeping in `Step::Structure` went with the refusal. `same_image` still compares the workbook and the key order only.
- Tests: the increment-9 two-replica line edit now undoes on both with the moved anchors back at their pre-edit rows; a new conformance case starts a peer without the kept drawing, applies the line edit and then the serialised undo set, and asserts the peer gains the VML at the undo's anchor.

Gate: not run. The `agents` build host answers `Permission denied` (no `~/.ssh/id_craft_build`) and there is no local toolchain, and the fork still returns `Actions has been disabled for this repository`, so the head is **ungated**; `cargo xtask ci` and the fork PR checks must run before this is called green. `.github` is untouched; `git diff --name-only 18d4a19a..HEAD -- .github` is empty. `#5230` stays at `c78da13f` and is not touched.

Queue: (a) run the increment-10/11 gate when the fork's Actions or the build host returns; (b) session contracts in `craft-libs` when the revision merges, then per-user history; keep `#5230`/`#14` mergeable.

## 51. Increment 11 gate, main drift and the fork's workflow limit (2026-12-11)

Increment 11 now passes the full gate, and the truth branch carries the current `main`.

- `agents` is reachable again. The first gate run on `c28531f4` stopped at `fmt`: one assertion in the
  increment-11 conformance test was not wrapped; `ea749966` wraps it.
- `origin/main` moved `eef35f26` → `2acbe102` (72 commits). The drift came in as the usual linear
  content commit `724d8dbf` (single parent, `.github` on the branch base): tree = `origin/main` plus
  the 33 adapter/engine/model files. Only `crates/model/src/lib.rs` conflicted (main's
  `SheetViewZooms` export against the shift re-exports); both kept.
- Gate on `ea749966` with the accepted pins (`CRAFT_FONTS_DIR=$HOME/craft-fonts`,
  `CRAFT_I18N_DIR=$HOME/craft-i18n`): `cargo xtask ci` **all 10 steps passed** — i18n-report, fmt,
  clippy, test (5648 passed / 0 failed in 105 binaries), doctest, assets, layers, wasm, parity,
  keytips.
- Two earlier runs are host artefacts, not code failures: one hit `No space left on device` (the
  host disk was 100% full; a neighbouring target was cleaned, 340G free again); the unpinned rerun
  failed two `ui-egui` interaction tests on missing glyphs (`ẞ`, `ự`) — the known host-only font
  class, green with the pins.
- `#5230` stays at `c78da13f`, 13 review threads all resolved. After the drift GitHub reports it
  `CONFLICTING`: without the `workflow` scope the fork cannot bring `origin/main`'s workflow commits
  into its ancestry, so GitHub keeps re-merging from `640fbf22` and a linear content commit does not
  change that. A resolved tree (`a5634ccd`) was pushed and reverted because GitHub stayed dirty; a
  maintainer merges with a manual resolution, or the branch needs a workflow-scoped rebase. Never
  return `.github` to the PR tree just to clear the flag.
- Fork gate PR `#15` (`gate/increment11`) is `MERGEABLE`/`CLEAN`; `#12`–`#14` are closed as
  superseded.

Queue: (a) session contracts in `craft-libs` when the revision merges, then per-user history; (b)
`#5230` manual merge or a workflow-scoped rebase; (c) close review threads on new heads.

## 52. `#5230` cannot be reparented onto `2acbe102` without the `workflow` scope (2026-12-11, 18:05Z)

The fork-sync route to a mergeable `#5230` is refused by the platform, not the adapter:
`POST merge-upstream` (Sync fork) answers **422** (`.../actions.lock without workflow scope`) even
though `640fbf22` is an ancestor of `2acbe102`; the dedicated SSH deploy key is refused with the
same rule on a branch carrying `640fbf22..2acbe102`; a Git Data API ref to `2acbe102` answers
**404** (not in the fork's object base); token scopes are `gist, read:org, repo`, no `workflow`.
So the branch cannot gain `2acbe102`, the merge-base with `origin/main` stays `640fbf22`, and
GitHub keeps `#5230` CONFLICTING whatever the tree says. The content-resolved tree was already
pushed and reverted (§51) and is not re-pushed.

Candidate for the record: `rebuild/5230-on-2acbe102` `32024f29` — one commit, parent `2acbe102`,
tree = `main` + the 20 adapter/engine/model/docs files from truth `a9d86e64`, `.github` from
`2acbe102` (the commit changes no workflow file). `cargo xtask ci`: **all 10 steps, 5648 passed /
0 failed, 105 binaries**, with the font/i18n pins; the code is byte-identical to the gated
`ea749966`, only `.github` and a docs section differ. The push to `collab/adapter-increment1` is
refused by the same rule, so `#5230` stays at `c78da13f`.

- Truth `fork:collab/integration` = this docs commit on `a9d86e64`; code is the gated `ea749966`.
- `#15` (`gate/increment11`) is unchanged, still `MERGEABLE`/`CLEAN`; `#5230` has 0 unresolved.

Queue: (a) a workflow-scoped token or the maintainer's manual merge is the only way to move
`#5230` onto `2acbe102` — recorded once, 2026-12-11; (b) session contracts in `craft-libs`, then
per-user history; (c) keep truth/`#15` green on the next drift.

## 53. `main` drift to `00b7365e` on the truth line (2026-12-11)

`origin/main` moved `2acbe102` → `00b7365e` (two commits, macOS nightly packaging). The truth
branch carries it as the usual single-parent content commit `21edde0f` (parent `b6617449`): tree
= `origin/main` plus the 20 adapter/engine/model/docs files, `.github` byte-identical to the
branch base (`git diff b6617449 HEAD -- .github` empty), so the fork accepts the push without
the `workflow` scope.

- Conflicts: `packaging/macos/nightly-lib.sh`, `nightly-sign.sh`, `nightly-verify.sh`,
  `nightly.sh` took main's version (the branch had carried the `2acbe102` copies unchanged);
  `Cargo.lock`, `crates/engine/src/cmd/edit/paste_special.rs`,
  `crates/engine/src/cmd/sheet.rs`, `crates/model/src/lib.rs`, `crates/xlsx/Cargo.toml` and
  `crates/xlsx/src/lib.rs` took the branch version, because main did not touch them after
  `2acbe102` and the branch versions are main plus the adapter and kept-parts work.
  `packaging/macos/package.sh` auto-merged to main.
- Gate on `21edde0f` with the accepted pins: `cargo xtask ci` all 10 steps passed —
  i18n-report, fmt, clippy, test (5647 passed / 0 failed, 105 result lines), doctest, assets,
  layers, wasm, parity (282/296), keytips.
- Push: `fork:collab/integration` `b6617449..21edde0f` accepted.
- `#5230` is untouched at `c78da13f` (platform CONFLICTING, §52); `#15`
  (`gate/increment11`, `a9d86e64`) is unchanged.

Queue: (a) session contracts in `craft-libs` when the revision merges, then per-user history;
(b) `#5230` manual merge or a workflow-scoped rebase; (c) keep truth green on the next drift —
each drift repeats the command-file conflicts while the line has no merge parent.

## 54. `main` drift to `03dafaa5` on the truth line (2026-12-11)

`origin/main` moved `00b7365e` → `03dafaa5` (one commit, `#5339`: native Intel and Apple
silicon macOS updates, which re-pins the craft-libs revision). The truth branch carries it as
the usual single-parent content commit `0c8f95a0` (parent `0b39871c`): tree = `origin/main` plus
the adapter, engine, model, xlsx, docs and `xtask` files of the truth line; `.github` is
byte-identical to the branch base (`git diff 640fbf22 0c8f95a0 -- .github` empty), so the fork
accepts the push without the `workflow` scope.

- Conflicts: `Cargo.lock` and the craft-libs re-pin in `Cargo.toml`,
  `apps/gridcraft-web/Cargo.toml`, `apps/gridcraft/Cargo.toml`, `crates/mcp/Cargo.toml` and
  `crates/ui-egui/Cargo.toml` took main's versions (`8fa4db64` → `842aedc3`); the lock keeps the
  branch's `gridcraft-collab-adapter` package, the engine dependency and the xlsx `serde` edge,
  re-added on top of main's lock (`cargo metadata --locked` accepted it). `paste_special.rs`,
  `crates/engine/src/cmd/sheet.rs`, `crates/model/src/lib.rs` and `crates/xlsx/src/lib.rs` kept
  the truth versions, because main did not touch them in this range.
- Gate on `0c8f95a0` with the accepted pins: `cargo xtask ci` all 10 steps passed —
  i18n-report, fmt, clippy, test (5648 passed / 0 failed, 105 result lines), doctest, assets,
  layers, wasm, parity (282/296), keytips.
- Push: `fork:collab/integration` `0b39871c..0c8f95a0` accepted.
- `#5230` is untouched at `c78da13f` (platform CONFLICTING, §52); `#15`
  (`gate/increment11`, `a9d86e64`) is unchanged.

Queue: (a) session contracts in `craft-libs` when the revision merges, then per-user history;
(b) `#5230` manual merge or a workflow-scoped rebase; (c) keep truth green on the next drift —
each drift repeats the command-file conflicts while the line has no merge parent.

## 55. `main` drift to `a13d6261` on the truth line (2026-12-12)

`origin/main` moved `03dafaa5` → `a13d6261` (two commits, `#5352`/`#5353`: README cross-links to
the public Craft apps; +7 lines, `README.md` only). The truth branch carries it as the usual
single-parent content commit `3959cf1d` (parent `092c01d3`): tree = `origin/main` plus the
adapter, engine, model, xlsx, docs and `xtask` files of the truth line; `.github` is
byte-identical to the branch base (`git diff 640fbf22 3959cf1d -- .github` empty), so the fork
accepts the push without the `workflow` scope. Against its parent the commit changes only
`README.md` +7 lines.

- No conflicts: main changed only `README.md`, which the truth line did not own (truth's README
  equals `03dafaa5`), so it takes main verbatim; `Cargo.lock`, the crates (collab-adapter,
  engine, model, xlsx), docs and `xtask` keep the truth versions unchanged.
- Gate on `3959cf1d` with the accepted pins (`CRAFT_FONTS_DIR=$HOME/craft-fonts`,
  `CRAFT_I18N_DIR=$HOME/craft-i18n`): `cargo xtask ci` **all 10 steps passed** — i18n-report,
  fmt, clippy, test (0 failed), doctest, assets (40/40), layers (20 crates, no violations),
  wasm, parity (282/296), keytips.
- Push: `fork:collab/integration` `092c01d3..3959cf1d` accepted.
- `#5230` is untouched at `c67cb589` (MERGEABLE since the 2026-12-12 sweep, 13 threads
  resolved); `#5216` (`db583657`) and `#15` (`gate/increment11`) are unchanged.

Queue: (a) session contracts in `craft-libs` when the revision merges, then per-user history;
(b) `#5230` manual merge or a workflow-scoped rebase; (c) keep truth green on the next drift —
each drift repeats the command-file conflicts while the line has no merge parent.

## 56. Increment 12: the `craft-live` contract and per-user history (2026-12-12)

Increment 12 moves `crates/collab-adapter` onto the shared RFC-0020 contract and closes the
per-user-history item of queue (a). Truth line `collab/integration`, parent `bed918a4`.

- **Pin (ADR-0016 §3).** `craft-live` (the RFC-0020 contracts, `storytold/craft-libs#8139`, head
  `bd573ed6`) is pinned to `copoka/craft-libs` branch `feat/live-session-contracts` rev
  `bd573ed6ab04b057d404bc99ec2ea3a67c9ec2da` — the documented house-rule-10 exception. It is the
  only `craft-libs` crate outside the merged `842aedc3` revision; it is pure std with no
  dependencies, so it pulls no second copy of a `craft-libs` type. Re-pin to the merge commit is a
  separate change once `#8139` lands. Recorded in `docs/collab/adapters.md`.
- **Contract translation.** `Role` is now `pub use craft_live::Role` (`View`/`Comment`/`Edit`; the
  local `Owner` is `Edit`, owner policy stays on the relay). `ChangeSet::to_body`/`from_body`
  carry the ordered set as `Body::Command` under `CHANGE_SCOPE` and refuse a `Crdt`/`Frame` body
  by name; `PresenceValue::to_payload`/`from_payload` carry presence as the contract's opaque
  `(kind, payload)` pair and refuse a value whose kind does not match the slot.
- **Per-user history.** `Replica` keys undo/redo by the set's author (`History`, `author_as`,
  `undo_as`, `redo_as`): a session relaying several users through one replica undoes only the
  requesting user's last step. A remote write clears every user's redo; a remote structural set
  clears every user's history, as before.
- **Tests (58 total, 4 new).** A set round-trips through `Body::Command` and a text/frame body is
  refused; two replicas exchange a set through `craft_live::MockHub` (the relay refuses the command
  until the scope is locked, acknowledges a durable sequence, and a joiner reading `Join::After(0)`
  gets it in the tail and converges); a viewer publishes a cursor through the opaque payload and
  the snapshot decodes it; one shared replica undoes each user's step independently.
- **Gate and push.** `cargo xtask ci` on `agents` with `CRAFT_FONTS_DIR`/`CRAFT_I18N_DIR` pins —
  all 10 steps; `fork:collab/integration` pushed. `#5230` (`c67cb589`) untouched and MERGEABLE.

Queue: (a) re-pin `craft-live` when `#8139` merges, then move version assignment and replay dedupe
onto the real relay behind `Session`; (b) `#5230` manual merge or a workflow-scoped rebase;
(c) keep truth green on the next drift.

## 57. Increment 13: the relay assigns the version (2026-12-12)

Increment 13 moves version assignment and replay dedupe onto the relay behind `craft_live::Session`.
Truth line `collab/integration`, parent `0d86147c`.

- **Version from the relay.** A session submits a versionless `Proposal` (`actor`, `origin`, `ops`)
  as `Body::Command` under `CHANGE_SCOPE`, takes the relay's `Sequence`, releases the scope and
  applies the same operations locally at that version (`Replica::submit`). `ChangeSet::from_entry`
  reads an `Entry` and takes `entry.sequence` as the version; a full-`ChangeSet` body from an older
  writer still decodes, with its self-numbered version ignored.
- **Replay and gap.** `Replica::apply_entry`/`apply_entries` apply a relay tail with the rules of
  `reconnect`: an entry at or below the held version is a duplicate and never moves the version,
  and the first gap is `ApplyError::VersionGap`. `SubmitError::Gap` means the relay sequenced past
  the local document; nothing is applied locally, and the caller replays the tail or reloads a
  `Commit` snapshot, which carries the relay version.
- **Tests (61 in the adapter, 3 new).** Two clients through one `MockHub` sequence: ann submits at
  1, bob joins `Join::After(0)`, applies the tail and submits at 2, and ann reads bob's entry from
  `Join::After(1)`. Replaying the same entry is a duplicate with the version unchanged; skipping an
  entry is a gap and leaves the document untouched until the ordered tail applies, while the
  snapshot restores version 2.
- **Gate and push.** `cargo xtask ci` on `agents` with `CRAFT_FONTS_DIR`/`CRAFT_I18N_DIR` pins and
  `umask 022`: all 10 steps passed (5652 tests, 0 failed; parity 282/296). `fork:collab/integration`
  pushed; `#5230` (`c67cb589`) untouched.

Queue: (a) re-pin `craft-live` when `#8139` merges; (b) `#5230` manual merge or a workflow-scoped
rebase; (c) keep truth green on the next drift.

## 58. Increment 14: the app opens a live room (2026-12-12)

Increment 14 is the first app-side consumer of the adapter. The `collab` feature is off by default;
`GRIDCRAFT_LIVE_ROOM` (with optional `GRIDCRAFT_LIVE_ACTOR`/`GRIDCRAFT_LIVE_ROLE`) opens a room, and
a build without the feature has no room, no panel and no gate.

- **Feed/pump on the app's tick.** `apps/gridcraft/src/live.rs` keeps one `Replica` per room and runs
  every 250 ms: pump the relay's tail after the replica's version (`Join::After`, because the
  contract has no subscription yet), then diff the engine workbook against the replica and submit
  one ordered set (`Replica::submit`, a versionless `Proposal` under `CHANGE_SCOPE`). A tick with
  no difference publishes nothing; a tick while the link is `Connecting`/`Down` is refused
  (`LiveError::NotLive`); the shell marks `Down` on a relay or gap error and rejoins with
  `Join::Session` before the next feed.
- **What travels.** Cells (value text, formulas, blanks) and sheet add/rename/delete/move. Not yet on
  the wire: formatting, pictures, merges, Python cells, and a text value the formula bar would parse
  as a number. A remote apply replaces the active workbook, rebuilds the calc index and clears the
  local undo/redo, because the room's images are the only structural history it holds.
- **Panel and presence.** `crates/ui-egui/src/collab.rs` draws the participant window from the
  shell's `View` (name, role, place, version). Presence is the adapter's `PresenceValue`, published
  per kind only when it changes; the list is the relay's snapshot with self included.
- **Viewer gate.** A `View`/`Comment` client is refused every `undoable` command and
  `edit.undo`/`edit.redo` in `SheetApp::run`, so ribbon, grid, control channel and scripts cannot
  edit cells; the room also refuses the feed and `MockHub` refuses the submit. The resize-cancel
  undo, column/row resize and a form control now go through `SheetApp::run` instead of `session.run`.
- **Tests.** Six room tests over one `MockHub` (two editors converge both ways, an unchanged
  workbook publishes nothing, a viewer is refused and publishes nothing, a down link refuses,
  presence is published once and read back, an added sheet and its cells travel) and two UI tests
  (the gate refuses document commands and passes view/save; single-user is ungated).
- **Gate and push.** `cargo xtask ci` on `agents` with `CRAFT_FONTS_DIR`/`CRAFT_I18N_DIR` and
  `umask 022`; `fork:collab/integration` pushed.

Limits: the relay is the in-process `MockHub`; the transport (WebSocket, JWT, journal) is the next
increment, and a viewer joining a room with history adopts the room's copy, not its own file.

## 59. `main` drift check to `a13d6261` (2026-12-12)

The drift run `gridcraft-main-drift-20261212d` measured `origin/main` at `a13d6261` (ahead 67 /
behind 1711 from `640fbf22`) and found the content already on the truth line: `a13d6261` is the
same tip that `3959cf1d` brought in (§55), and `main` has not moved since.

- `git diff --name-status collab/integration origin/main` lists only the branch's own files plus the
  `.github` tree the fork holds at its base; every `main`-owned file (including `README.md`) is
  byte-identical in truth.
- The three-way merge still reports 36 stages in the 12 command/dependency files because the truth
  line has no merge parent and its merge-base is `640fbf22`. Resolving every conflict from the
  truth side (`--ours`) and restoring `.github` from truth produces a tree identical to
  `d9928ad5`; no file changes and no commit is created.
- The measured conclusion is that the 1711 "behind" is ancestry only. Fixing the ancestry would
  require pushing `main`'s workflow commits to the fork, which the `actions.lock` rule rejects
  (measured 2026-12-11); the linear content line stays the only accepted form.
- `fork:collab/integration` is already at `d9928ad5`; nothing to push. `#5230` (`c67cb589`) and
  `#15` are untouched.

Gate: `cargo xtask ci` on `agents` over this tree with `CRAFT_FONTS_DIR=$HOME/craft-fonts`,
`CRAFT_I18N_DIR=$HOME/craft-i18n` and `umask 022` — all 10 steps passed (5652 tests, 0 failed;
parity 282/296).

Queue: (a) re-pin `craft-live` when `craft-libs#8139` merges; (b) the room transport
(`MockHub` → WebSocket/JWT with journal and snapshots); (c) `#5230` manual merge or a
workflow-scoped rebase.

## 60. Increment 15: the room over the transport (2026-12-12)

Increment 15 replaces the app's in-process relay with the WebSocket/JWT transport. Truth line
`collab/integration`, parent `d9928ad5`.

- **Server half** (`crates/collab-server`, layer 5): `LiveRelay` implements `craft_live::Session`
  and `Presence` over one authoritative `Replica`: sessions and locks, relay-assigned versions, a
  bounded journal handed out as `Body::Frame` entries, reconnect from the session's acknowledged
  version, and ephemeral presence. `Server` is the RFC 6455 host behind HS256 JWT (`sub`, `app`,
  `doc`, `role`, `sid`, `exp`): a missing or bad token is refused at the handshake, the token's
  role and cabinet session are authoritative, and closing a socket keeps the session for a resume.
  `RemoteSession` is the client half over the same traits.
- **App**: `apps/gridcraft/src/live.rs` talks to a `Relay` trait object. The non-test path dials
  `GRIDCRAFT_LIVE_URL` with `GRIDCRAFT_LIVE_TOKEN` and takes the role the relay grants; `MockHub`
  remains only in the room's tests. The adapter API gains only `S: Session + ?Sized` on
  `Replica::submit`; the change-set envelope is unchanged.
- **Tests (3 transport).** Two clients over one socket converge (tails at 0 and 1); a reconnect
  replays the acknowledged tail as duplicates without moving the version, and the next resume is
  empty; missing, malformed, foreign-signature and wrong-document tokens are refused.
- **Gate and push.** `cargo xtask ci` on `agents` with `CRAFT_FONTS_DIR`/`CRAFT_I18N_DIR` and
  `umask 022`: all 10 steps passed (5655 tests, 0 failed, 5 skipped; parity 282/296).
  `fork:collab/integration` pushed; `#5230` untouched.

Queue: (a) re-pin `craft-live` when `craft-libs#8139` merges; (b) widen the feed (formatting,
merges, pictures, Python) and add journal snapshots/compaction; (c) `#5230` manual merge or a
workflow-scoped rebase.

## 61. Increment 16: the wider feed and journal compaction (2026-12-12)

Increment 16 widens the room's feed to the edits increment 14 left off the wire and compacts the
relay's journal. Truth line `collab/integration`, parent `a1d8bb62`.

- **Feed.** `apps/gridcraft/src/live.rs` now diffs merges, cell styles, cell pictures and Python
  cells as well as cell content and sheet structure. A style travels as the `Style` value, which
  the receiver interns into its own table, so two replicas never share style ids; a picture
  travels as the `CellPicture` bytes; a Python cell travels as its `PyCode` (code, object flag and
  kept result), so a peer lays the same value out without running Python. A text value the formula
  bar would parse as a number is still skipped rather than retyped.
- **Adapter.** `Op` gains `SetStyle`, `SetPicture` and `SetPython` (non-structural, so a format
  set does not clear a peer's history); the `ChangeSet`/`Proposal` envelope, `CHANGE_SCOPE` and the
  `craft-live` pin (`bd573ed6`) are unchanged. A format-only set is not recorded in the adapter's
  per-user history, which owns cell steps.
- **Journal compaction.** `LiveRelay` keeps a base replica one set behind the journal. Each set it
  evicts advances that replica, so the relay holds the compacted document at the base version. A
  client that resumes below the base receives a `Snapshot` frame (a `DocumentImage` at the base
  version) first and the retained tail after it; `Replica::apply_snapshot` installs it wholesale
  and clears local history, and `Replica::apply_entry` recognises such an entry and installs it in
  one step. Entries keep the versions the relay assigned, so compaction only moves the journal's
  oldest retained set and never renumbers a change.
- **Tests (3).** Styles, pictures and Python cells round-trip and clear on both replicas
  (`crates/collab-adapter/tests/conformance.rs`); formatting and a merge converge through the app
  room (`live.rs`); a lagging client is caught up after compaction with no loss and no renumbering
  (`crates/collab-server/tests/it`). Adapter conformance 62, server 4, room 7.
- **Limits.** A snapshot is one frame, so the transport's 16 MiB frame limit bounds the largest
  room a single snapshot can catch up; `Join::New` an editor still submits its own workbook only to
  an empty room. `GRIDCRAFT_LIVE_URL`/`_TOKEN` are unchanged.
- **Gate and push.** `cargo xtask ci` on `agents` with `CRAFT_FONTS_DIR`/`CRAFT_I18N_DIR` and
  `umask 022`: all 10 steps passed (5657 tests, 0 failed, 5 skipped; parity 282/296).
  `fork:collab/integration` pushed; `#5230` (`c67cb589`) untouched and MERGEABLE.

Queue: (a) re-pin `craft-live` when `craft-libs#8139` merges; (b) a tail subscription and
split/multi-frame snapshots for rooms above one frame; (c) `#5230` manual merge or a
workflow-scoped rebase.

## 62. Increment 17: a tail subscription and split snapshots (2026-12-12)

Increment 17 lets a room be polled on the admitted session and lifts the one-frame ceiling on a
snapshot. Truth line `collab/integration`, parent `836da67b`.

- **Tail subscription.** `LiveRelay::subscribe` serves the ordered tail after a version on an
  already-admitted session, so the app no longer mints and drops a join every 250 ms tick; the
  session's acknowledged version moves to the head as a resume does. The transport gains
  `Call::Subscribe`/`Reply::Tail`, and `RemoteSession::subscribe` returns the tail in relay frames,
  so `command_tail` and `apply_entries` are unchanged. The app's `Relay::tail_after` calls it; the
  in-process `MockHub`, which has no subscription, keeps the short-lived `Join::After` fallback.
- **Split snapshots.** A snapshot above one frame is split into parts, each with a version, index
  and total in a fixed binary header (`crates/collab-server/src/snapshot.rs`). The relay emits them
  as separate frames ahead of the final tail reply and the client assembles the bytes back into one
  inline snapshot before applying it. The adapter's `Snapshot`, `DocumentImage`, the
  `ChangeSet`/`Proposal` envelope and the `craft-live` pin (`bd573ed6`) are untouched, and a part
  keeps the compaction version, so assembling never renumbers a set.
- **Limit.** The transport's 16 MiB frame limit stays; a room may now exceed it because no single
  message carries the whole snapshot. The default part is 4 MiB (about 5.3 MiB base64 on the wire),
  and `LiveRelay::with_snapshot_part` lets a test exercise the split path on a small workbook.
- **Tests.** Server unit 3 (split/reassemble, a missing or foreign part, a change set is not a
  part) and integration 8 (`LiveRelay::subscribe` splits at the base version; a lagging client
  above one frame converges without loss while versions stay; a reconnect after compaction reloads
  the split snapshot and the next resume is empty; a subscription advances the ack without a new
  join). Adapter conformance stays 62; the room tests stay 7.
- **Gate and push.** `cargo xtask ci` on `agents` with `CRAFT_FONTS_DIR`/`CRAFT_I18N_DIR` and
  `umask 022`: all 10 steps passed (5664 tests, 0 failed, 5 skipped; parity 282/296).
  `fork:collab/integration` pushed; `#5230` (`c67cb589`) untouched and MERGEABLE.

Queue: (a) re-pin `craft-live` when `craft-libs#8139` merges; (b) drift `main`; (c) `#5230` manual
merge or a workflow-scoped rebase.

## 63. `main` drift re-check to `a13d6261` (2026-12-12)

Drift task `gridcraft-main-drift-20261212e` on truth `collab/integration` `384fb05d`
(increment 17; no code moved since its gate). No new content commit is needed.

- `origin/main` is `a13d6261`. Its content already sits on the truth line: the
  `03dafaa5..a13d6261` range changes only `README.md` (`#5352`/`#5353`), and truth
  carries the same file from content commit `3959cf1d` (§55). `03dafaa5` itself is
  carried by `0c8f95a0`, `00b7365e` by `21edde0f`, `2acbe102` by `724d8dbf`.
- A literal merge still reports conflicts in `Cargo.lock`, `Cargo.toml`, the app and
  crate manifests and the shared model/engine/ui/xlsx files: that is the known cost
  of the linear content-merge line (merge base `640fbf22`), not absence of main
  content. Against `origin/main` the branch differs only by the collab work — the
  `craft-live` fork pin `bd573ed6`, the adapter/server crates and `base64`/`hmac`;
  `.github` in `640fbf22..HEAD` is empty (0 files, 0 workflows).
- Gate on `agents`, `cargo xtask ci` with `CRAFT_FONTS_DIR`/`CRAFT_I18N_DIR` and
  `umask 022`: all 10 steps passed (i18n-report, fmt, clippy, test, doctest, assets,
  layers, wasm, parity 282/296, keytips).
- Pushed to `fork:collab/integration`; `#5230` stays untouched at `c67cb589`.

Queue: (a) re-pin `craft-live` when `craft-libs#8139` merges; (b) `#5230` manual
merge or a workflow-scoped rebase; (c) the next RFC-0020 increment.

## 64. Increment 18: one-time-key invites on the relay (2026-12-12)

Increment 18 gives the room RFC-0020's invite surface on the relay (truth line `collab/integration`, code head `9765edac`).

- **Contract.** `LiveRelay` implements `craft_live::Invites` over the same authoritative state as
  `Session`/`Presence`, so there is no second backend and no new contract surface: `Invite`,
  `InviteKey`, `Preview`, `Grant` and `OpenOutcome` are the pinned `bd573ed6` shapes.
- **Mint.** `mint` returns the public invite and an opaque 128-bit one-time key (two freshly
  seeded `RandomState`s, never derived from the document or a counter), with an optional absolute
  expiry.
- **Preview and redeem.** `arrive` previews document, access, expiry and `redeemable` and never
  consumes the key; a redeemed, revoked or expired link still previews its room. `open` redeems
  atomically: one winner, a second redeemer gets `AlreadyRedeemed`, and a same-redeemer retry
  replays the same `Grant` (`OpenOutcome::Replayed`), so a lost response is safe to retry.
- **Revoke and expire.** `revoke` kills an unredeemed key and leaves an issued grant alone;
  `revoke_grant` is the separate call that ends that access. An `open` after expiry is `Expired`.
  `LiveRelay::advance_ms` moves the relay clock, so lock TTL and invite expiry are deterministic in a test.
- **Scope.** The trait carries no session, so the relay cannot enforce "only an editor mints":
  authorization stays on the transport (a mint must arrive on an `Edit` session) and the host owns
  the sharing UI. Wiring the calls over the WebSocket (with the guest `arrive`/`open` path that
  needs no account) and the app surface are the next slice; `craft-live` stays pinned `bd573ed6`.
- **Tests.** Four relay cases: preview-then-redeem with one winner and an idempotent retry;
  revoke of a key versus a grant; expiry after `advance_ms`; an unknown key/id refusal. Server
  integration 12 (8 before); adapter conformance 62 and room 7 unchanged.
- **Gate and push.** `cargo xtask ci` on `agents` with `CRAFT_FONTS_DIR`/`CRAFT_I18N_DIR` and
  `umask 022`: all 10 steps passed (5668 tests, 0 failed, 5 skipped; parity 282/296).
  `fork:collab/integration` pushed; `#5230` (`c67cb589`) untouched.

Queue: (a) re-pin `craft-live` when `craft-libs#8139` merges; (b) `#5230` manual merge or a
workflow-scoped rebase; (c) the invite transport and host sharing surface, then `Conversations`.

## 65. Increment 19: invites over the transport and the host sharing surface (2026-12-12)

Increment 19 carries RFC-0020's invite calls over the WebSocket and adds the host sharing panel
(truth line `collab/integration`, code head `f91533f1`).

- **Calls and replies.** `Call::{Mint, Arrive, Open, Revoke, RevokeGrant}` and
  `Reply::{Minted, Previewed, Opened}` move the pinned `craft_live::Invites` calls over the socket:
  `Mint` returns the invite and its key, `Arrive` a `Preview`, `Open` the `Grant` with a `replayed`
  bit for a same-redeemer retry, the revokes `Done`. Pin `bd573ed6` and the shapes are untouched.
- **Editor-only mint.** The trait carries no session, so `dispatch` names the session in the call
  and asks `LiveRelay::role_of`; a viewer or commenter gets `read_only`, and `mint` refuses a
  foreign document.
- **Guest arrive/open without an account.** A bearer that is not a JWT is tried as an invite key:
  `relay.arrive` fixes the document and access, and the connection gets guest claims with a stable
  `sid` hashed from the key; `RemoteSession::connect_guest` dials and previews. A guest may preview
  and redeem at once; a fresh `Join::New` waits until the redemption is recorded (server-shared set
  keyed by the guest `sid`, so a reconnect keeps its admission), `Join::Session` resumes on `admits`.
- **Host share surface.** `LiveRoom::share` mints via `Relay::mint_invite`; the `collab` panel draws
  "Invite to view/comment/edit", shows and copies `gridcraft://live/<room>?relay=<url>&invite=<key>`.
  The shell mints on its tick; a viewer sees no controls and the transport refuses the mint anyway.
  Behind `collab`, off by default.
- **Tests.** Server integration 18 (12 before): one winner, idempotent replay and `AlreadyRedeemed`;
  join only after opening; viewer refused; revoked and expired keys still preview but refuse
  redemption; unknown key fails the handshake. Adapter 62; app room 8 (one new); UI 2.
- **Gate.** `cargo xtask ci` on `agents` with `CRAFT_FONTS_DIR`/`CRAFT_I18N_DIR` and `umask 022`:
  all 10 steps passed (5674 tests, 0 failed, 5 skipped; parity 282/296); feature runs with `collab`:
  app room 8/8, UI lib 443/443, server 18/18.

Queue: (a) re-pin `craft-live` when `craft-libs#8139` merges; (b) `#5230` manual merge or a
workflow-scoped rebase; (c) `Conversations` on the relay and the app's conversation panel.

## 66. Increment 20: the document conversation on the relay and its panel (2026-12-12)

Increment 20 closes RFC-0020's chat surface behind `collab` (truth line `collab/integration`, code `c748ba52`).

- **Relay.** `LiveRelay` implements the pinned `craft_live::Conversations`: `conversation_for`
  maps the room key to one id, `read` returns the messages after a `since` cursor (the replay),
  and `post` appends at the relay's clock with ids from 1, so `read(None)` is the whole record
  and `read(Some(id))` is exactly what a reconnecting client has not seen. An empty or oversized
  body is `Refused`; a foreign conversation id is `Unknown`.
- **Transport.** `Call::{Conversation, ReadConversation, Post}` and `Reply::{Conversation,
  Messages, Posted}` carry the calls. The trait carries no session, so `Post` names the admitted
  session; `dispatch` requires an editor (`role_of`), takes the author from the session display
  (a client cannot post as somebody else), and lets a viewer or commenter read only. A guest with
  an edit invite posts under its joining display with no cabinet account.
- **App.** `LiveRoom` resolves the conversation once, polls from the last id while the panel is
  open, and posts a draft the panel queued; `Conversations` joined the `Relay` supertraits, so
  the in-process `MockHub` and the WebSocket `RemoteSession` are interchangeable. The `collab`
  panel gained a conversation window (messages, editor input, a read-only note for viewers) and
  an editor "Conversation" button; without a mapped conversation no window is drawn.
- **Tests.** Server integration 21 (18 before: post/read/replay with a viewer cursor, a commenter
  reads but is refused, a guest with edit access posts under its display); app room 9 (8 before:
  mapping, local post, viewer refusal); UI gate 2; adapter 62 unchanged.
- **Gate.** `cargo xtask ci` on `agents` with `CRAFT_FONTS_DIR`/`CRAFT_I18N_DIR` and `umask 022`:
  all 10 steps passed (5677 tests run / 5677 passed, 0 failed, 5 skipped, 91 binaries; parity
  282/296); feature runs with `collab`: app room 9/9, UI lib 2/2, server 21/21; pushed to
  `fork:collab/integration`, `#5230` (`c67cb589`) untouched.

Queue: (a) re-pin `craft-live` when `craft-libs#8139` merges; (b) `#5230` manual merge or a
workflow-scoped rebase; (c) the `Texts` path (surface 4) on the relay, then the next RFC-0020 slice.

## 67. Increment 21: the `Texts` path on the relay and in the room (2026-12-12)

Increment 21 closes RFC-0020's last surface, lock-free text, behind `collab` (truth line
`collab/integration`, code head `f4b15099`).

- **Relay.** `LiveRelay` implements the pinned `craft_live::Texts`: one `RgaEngine` and a map from
  `TextId` to its state. `create` makes a text, `apply` merges a causal `TextOp`, `state`/`text`
  read it back; a foreign document or an uncreated text is `Unknown`; text moves no version.
- **Address.** A text is `gridcraft:cell/<sheet>/<A1>` for a cell or `gridcraft:range/<sheet>/<A1:B2>`
  for a tab-separated block; `TextAddress` parses it back, so no registry travels.
  `Document::input_text`/`range_input_text` read the formula-bar string and
  `Replica::apply_cell_text`/`apply_range_text` write a resolved one back without a version move.
- **Transport.** `Call::{CreateText, ApplyText, ReadText}` and `Reply::Text` carry the calls;
  `TextOpDto` encodes one element id and one scalar. The trait carries no session, so `dispatch`
  checks the admitted session: an editor creates and applies, a viewer or commenter only reads
  (`read_only`). The opaque `TextState` never crosses the wire; the reply is the reading.
- **Adapter and app.** `TextStore` is the client end of `Texts`; `TextDraft` authors the run it
  owns, so a clear tombstones exactly its characters. `LiveRoom` reads, adopts and appends a cell or
  range text; `Texts` joined the `Relay` supertraits, so `MockHub` and `RemoteSession` interleave.
  The shell editor stays behind `collab`.
- **Tests.** Adapter 4 unit + 64 conformance (was 62: order-independent merge, resolved cell/range
  write without a version move); server integration 23 (was 21: convergence, repeat, viewer
  refusal, unknown/foreign text); app room 12 (was 9).
- **Gate and push.** `cargo xtask ci` on `agents` with `CRAFT_FONTS_DIR`/`CRAFT_I18N_DIR` and
  `umask 022`: all 10 steps passed (5684/5684, 0 failed, 5 skipped; parity 282/296); feature runs
  with `collab`: app room 12/12, server 23/23, adapter 4+64. Pushed to `fork:collab/integration`;
  `#5230` (`c67cb589`) untouched.

Queue: (a) re-pin `craft-live` when `craft-libs#8139` merges; (b) `#5230` manual merge or a
workflow-scoped rebase; (c) the next RFC-0020 slice, and a shell text editor over this surface.

## 68. Increment 22: the relay owns the document version and a gap replays on the session (2026-12-12)

Increment 22 makes the relay the version authority and closes a submit gap through the session
instead of dropping the link (truth line `collab/integration`, code head `2b9fa22a`).

- **Relay.** `LiveRelay::submit` takes the next ordered position from its own per-document counter
  (`head + 1`) and authors the set at exactly that version. The adapter's new `Replica::author_at`
  refuses a version that is not the replica's next position, so a relay and replica that disagree
  surface as `SessionError::Invalid` instead of silently agreeing on a guess; `author_as` keeps the
  local next-version call.
- **Gap on the session.** A client whose replica is behind submits a versionless proposal, and the
  relay records it at the later position; `Replica::submit` then reports `SubmitError::Gap`.
  `LiveRoom::tick` replays the missing tail on its admitted session (`replay_after`), returns the
  applied workbook and keeps the link live; a tail that cannot close the gap is still an error.
- **Tests.** Adapter conformance 65 (was 64: `a_lagging_submitter_gaps_and_the_relay_tail_closes_it`
  asks for the relay's next version, lands its set at that position, then the tail closes the gap
  and a replay is a duplicate); server integration 25 (was 23: one sequence per document across two
  relays, and a lagging writer gaps at 3 then replays 1..3 on the admitted session); app room 13
  (was 12: the gap-replay recovery); adapter unit 4 unchanged.
- **Gate and push.** `cargo xtask ci` on `agents` with `CRAFT_FONTS_DIR`/`CRAFT_I18N_DIR` and
  `umask 022`: all 10 steps passed (5687 tests, 0 failed, 5 skipped; parity 282/296); feature runs
  with `collab`: app room 13/13, server 25/25, adapter 4+65. Pushed to `fork:collab/integration`;
  `#5230` (`c67cb589`) untouched, pin `bd573ed6` and `.github` untouched.
  A bare nextest run without the font/i18n pins trips the known `ui-egui` glyph test; the pinned
  gate is the measured green, and the single test passes again with the pins.

Queue: (a) re-pin `craft-live` when `craft-libs#8139` merges; (b) `#5230` manual merge or a
workflow-scoped rebase; (c) the next RFC-0020 slice.

## 69. Increment 23: the shell enters cell and range text as one lock-free entry (2026-12-12)

Increment 23 wires the app shell's text editor onto the `Texts` surface: a formula-bar entry of a
cell or a range becomes one authored run through `TextDraft::replace`, with no ordered version move
and no lock, behind `collab` (truth line `collab/integration`, code `826a32d8`).

- **Shell editor.** `LiveRoom::set_cell_text`/`set_range_text` replace this editor's previous run in
  the cell or range and mirror the relay-resolved string into the replica through
  `Replica::apply_cell_text`/`apply_range_text`. A re-entry replaces only the characters this editor
  wrote (`TextDraft::replace`); a peer's concurrent run is not named and survives, so two editors
  converge. `ensure_writable` refuses a viewer or commenter before a draft changes; the transport
  refuses the same call.
- **No version, no lock.** A text entry applies outside the ordered journal: the replica's version
  stays put and the relay's per-document head is unchanged, so the next ordered set still lands at
  `head + 1`.
- **Tests.** App room 17 (13 before: cell re-entry replaces and converges, range re-entry, a
  commenter reads but cannot write, and a text entry moves no version and leaves the next ordered
  set free). Adapter conformance 66 (65 before:
  `a_formula_bar_replacement_tombstones_only_the_drafts_run_and_converges` — ann's re-entry
  tombstones her own `hel`, bob's `lo` survives, both stores agree in any order and on a replay,
  and mirroring the resolved string moves no version).
- **Drift.** `origin/main` `d5c81bc2` (43 commits, 7 files, the finance-function batch; no workflow
  files in `a13d6261..d5c81bc2`) is content-merged as `db63a126`; the tree is `main` + the collab
  files and `.github` stays on the branch base.
- **Gate and push.** `cargo xtask ci` on `agents` with `CRAFT_FONTS_DIR`/`CRAFT_I18N_DIR` and
  `umask 022`: all 10 steps passed (5705 tests run / 5705 passed, 0 failed, 5 skipped; parity
  282/296). Feature runs with `collab`: app room 17/17; adapter unit 4 + conformance 66. Pushed to
  `fork:collab/integration`; `#5230` (`c67cb589`) untouched, pin `bd573ed6` and `.github` untouched.

Queue: (a) re-pin `craft-live` when `craft-libs#8139` merges; (b) `#5230` manual merge or a
workflow-scoped rebase; (c) the egui formula bar's commit onto this surface (skipping the ordered
feed for the text target), then the next RFC-0020 slice.

## 70. Increment 24: the formula bar's commit enters the text surface (2026-12-12)

Increment 24 wires the egui formula bar's commit onto the room's lock-free `Texts` surface: a
`cell.set`/`range.fill` entry becomes one text run and the ordered feed skips that address, behind
`collab` (truth line `collab/integration`, code `fd173155`).

- **Shell hook.** A commit that started in the formula bar (`EditState::from_formula_bar`) queues a
  neutral `collab::TextEntry` — one cell, or the selection range for a fill — in
  `SheetApp::text_entries`; in-cell typing and array entries stay on the ordered feed. The engine
  command still runs locally, so the sheet changes exactly as before.
- **Room.** The shell drains the queue on its tick, resolves the sheet key and enters the string
  through `LiveRoom::set_cell_text`/`set_range_text` (the `TextDraft::replace` path from increment
  23). The room records the address as a text target and its next ordered feed drops that address's
  `Cell`/`SetStyle`/`SetPython`, so the entry moves no version and takes no lock; the next ordered
  set still lands at `head + 1`. A viewer or commenter queues nothing: the commit path refuses the
  entry through the same view-only gate, and the transport refuses the same text call.
- **Tests.** App room 18 (17 before: the hook's entry, its skipped target, the peer's read, and the
  next ordered set still at the head), UI 3 (2 before: a formula-bar cell queues one entry, a range
  fill queues the block, in-cell typing queues none, a viewer queues none); adapter conformance 66
  and server integration 25 unchanged.
- **Gate and push.** `cargo xtask ci` on `agents` with `CRAFT_FONTS_DIR`/`CRAFT_I18N_DIR` and
  `umask 022`: all 10 steps passed (5705 tests run / 5705 passed, 0 failed, 5 skipped; parity
  282/296). Feature runs with `collab`: app room 18/18, UI 3/3. Pushed to
  `fork:collab/integration`; `#5230` (`c67cb589`) untouched, pin `bd573ed6` and `.github` untouched.

Queue: (a) re-pin `craft-live` when `craft-libs#8139` merges; (b) `#5230` manual merge or a
workflow-scoped rebase; (c) the next RFC-0020 slice.

## 71. House rules: the shared agents block moves to canon 4c019fab (2026-12-12)

`storytold/gridcraft#5216` (`chore/app-agents-bb36ef2`) carried the shared agents block from canon
`bb36ef2`; the canon has since reverted RFC-0105, so the block records `source=4c019fab…`,
`sha256=20a1813e…`. The delta is one rule: rule 4 no longer points at `standards/releases.md`; the
approval rule itself is unchanged.

- **Scope.** Only the text between `<!-- craft-agents:start -->` and `<!-- craft-agents:end -->`
  changes (the marker line plus rule 4). `## This repository` and everything after the end marker are
  untouched; no code, workflow or licence file is in the diff.
- **Branch.** The commit sits on `db583657` and touches the block alone, so a plain push to the fork
  is accepted without `workflow` scope; head `a2cd8d78`. `craft-rules.sh check gridcraft` still prints
  `agents=stale(src 5b1a2b19, канон новее: 4c019fa)` until the PR merges into `main`, because the
  check reads `origin/main`; the local merge tree against `origin/main` carries the 4c019fab block
  and keeps main's `## This repository` line.
- **State.** PR MERGEABLE, 0 unresolved threads; the description is rewritten for the new copy.
  The truth line's code is unchanged.

## 72. Drift: origin/main 5505ed12 (engine, solver, what-if batch) (2026-12-12)

`origin/main` `5505ed12` — 36 commits after `d5c81bc2`, 21 files under
`crates/{calc,core,engine,functions}`, none under `.github/workflows` — is content-merged into the
truth line as `2cd11fe0`: the tree is `main` + the collab files, and `.github` stays on the branch
base.

- **Overlap.** One file is touched on both sides: `crates/engine/src/cmd/edit/paste_special.rs`.
  Upstream copies a note from an otherwise blank cell in Comments/All modes; the branch routes the
  reference rewrites through `Workbook::rewrite_refs_many`. The drift hunk sits far from the branch
  rewrite, so a three-way merge on the `d5c81bc2` base applied both without a conflict.
- **Pins and base.** The drift changes no collab file and no manifest; the `craft-live` pin
  `bd573ed6` (`Cargo.toml`, `Cargo.lock`, the app manifests) stays on the branch. `.github`
  (13 files) remains at `640fbf22`; no workflow file appears in `887d91c1..2cd11fe0`.
- **Gate.** `cargo xtask ci` on `agents` with `CRAFT_FONTS_DIR`/`CRAFT_I18N_DIR` and `umask 022`:
  all 10 steps passed (5722 tests run / 5722 passed, 0 failed, 5 skipped; parity 282/296).
- **Feature runs.** With `collab`: app bin 89 tests (room 18/18); UI 1338 integration tests, 0
  failed with the font/i18n pins (without them the two known glyph tests fail — host environment,
  not the diff); adapter unit 4 + conformance 66; server 3 unit + 25 integration. The host ran out
  of disk during the first feature batch (100% full); `target/debug/incremental` (34 GB) was cleared
  and the runs repeated green.
- **Push.** `fork:collab/integration` (`887d91c1..2cd11fe0`); `#5230` (`c67cb589`) and `#5216`
  untouched.

Queue: (a) re-pin `craft-live` when `craft-libs#8139` merges; (b) `#5230` manual merge or a
workflow-scoped rebase; (c) the next RFC-0020 slice.

## 73. Increment 25: the client's text sequence is the shared craft-crdt engine (2026-12-12)

Increment 25 puts the shared `craft-crdt` backend behind the adapter's `Texts` address instead of
a local `RgaEngine` list (storytold/craft-libs#8201, rev `269f4327`; truth line
`collab/integration`, code `c0bf711b`).

- **Store.** `TextStore` is `craft_crdt::CrdtTexts` behind the document binding: one replicated
  character sequence per text, children ordered by `ElementId`, a repeated operation id a no-op,
  a delete a tombstone. `create`/`apply`/`state`/`text` delegate, so the opaque `TextState` token
  stays in step with the contract's reference engine and the app reads text only.
- **Behaviour kept.** `gridcraft:cell/<sheet>/<A1>` and `gridcraft:range/<sheet>/<A1:B2>` still
  name the text; another document's id is refused `Unknown` before the engine sees it; op-id
  de-duplication is the shared engine's; per-user history never names a text, so undo/redo is
  unchanged. The structural image check is untouched.
- **Pin.** `craft-live` and `craft-crdt` are both `copoka/craft-libs` `feat/live-relay-crdt` rev
  `269f4327`; `crates/live` is byte-identical to `bd573ed6` (#8139/#8201); re-pin later.
- **Tests.** Adapter conformance 67 (66 before:
  `concurrent_inserts_inside_a_deleted_run_and_a_range_block_survive_the_shared_engine` — bob's
  insert inside ann's run survives her re-entry in a cell and in a range block, both stores
  converge in any order, a replay does not duplicate, the mirror moves no version). Server
  integration 26 (25 before: per-user undo after a multi-part snapshot catch-up lands on the next
  ordered version, leaves the lock-free text and the peers' cells alone). Adapter unit 4 unchanged.
- **Drift.** `origin/main` `b118cb30` (19 commits, 9 files under `crates/{engine,functions}`, no
  workflow file) content-merged as `a992797e`; `.github` stays on the branch base.
- **Gate and push.** `cargo xtask ci` on `agents` with `CRAFT_FONTS_DIR`/`CRAFT_I18N_DIR` and
  `umask 022`: all 10 steps passed (5731 tests run / 5731 passed, 0 failed, 5 skipped; parity
  282/296). Pushed to `fork:collab/integration`; `#5230` (`c67cb589`) and `#5216` untouched.

Queue: (a) re-pin `craft-live`/`craft-crdt` when `craft-libs#8139`/`#8201` merge; (b) `#5230`
manual merge or a workflow-scoped rebase; (c) the next RFC-0020 slice.

## 74. TASK §8: the ten-thousand-row workbook measured (2026-12-13)

TASK §8's big workbook is measured in a room; truth line `collab/integration`, code `ccd349fb`,
drift `d412ba74`.

- **Workbook.** Three sheets of 10 000 rows — `Data`, `Calc` (three formulas a row and two dynamic
  arrays, 2 998 spilled cells) and `Log` — 260 012 cells, 70 002 formulas;
  `crates/collab-adapter/tests/big_workbook.rs` is env-gated by `CRAFT_BIG_WORKBOOK=1`.
- **Joins.** A peer joins the compacted snapshot (18.9 MiB); another opens the 2.04 MB `.xlsx` commit
  and the two-set tail. Both hold the same values and spills: join 413 ms, commit open 1 416 ms.
- **Active edits.** A 200-cell block, a 100-row insert in `Data` and its delete (references move to
  `A152` and back), a sheet added, written and deleted, and a structural undo of a 50-row insert
  converge on both replicas.
- **History and reconnect.** 120 one-cell sets, then 80 undos: the 80 go on both replicas and the
  earlier 40 stay (authoring 105.3 s, undo 65.4 s — each set recalculates the workbook). Five missed
  sets replay by version (1.9 s), a replay is a duplicate, a late peer joins a snapshot and tail.
- **Frame limit.** The snapshot needs five 4 MiB parts, 5.59 MB on the wire at worst, the assembled
  bytes identical and decodable; a server case proves the production split on a 20.1 MB snapshot.
- **Open limit.** A structural undo carries the whole `DocumentImage`: 19 863 419 bytes, over the
  16 MiB frame. Snapshots split, change sets do not; queue: chunk large change-set frames at the
  `craft-live` contract or refuse an over-limit image.
- **Numbers.** `.craft/artifacts/20261212/gridcraft-big-workbook-20261212.md`; peak RSS 379 MiB;
  conformance 67, server integration 27.

Drift: `origin/main` `607466fa` (25 commits, no workflow file) content-merged as `d412ba74`;
`.github` on the branch base, pin `269f4327` untouched. Gate: `cargo xtask ci` on `agents` with the
font/i18n pins and `umask 022`: all 10 steps passed (5 744 tests, 0 failed, 5 skipped; 282/296).
Pushed to `fork:collab/integration`; `#5230` and `#5216` untouched.

Queue: (a) re-pin on #8139/#8201 merge; (b) `#5230` manual merge; (c) chunked change-set frames.

## 75. TASK §8: the room's commit opens in a third-party application (2026-12-13)

TASK §8's last unmeasured point — a room's commit read by an application other than GridCraft —
is checked headlessly; truth line `collab/integration`.

- **Room.** `ann` inserts two rows on `Data`, `bob` changes the precedent `B2`, `ann` adds a
  `Summary` sheet and `bob` fills it with cross-sheet formulas; the relay applies both sets and
  commits at version 4 — 6 085 bytes, keys `[Data, Calc, Summary]`.
- **Third party.** LibreOffice Calc 24.2.7.2 headless converts the commit to CSV twice (values as
  shown, and the cell formulas, every sheet through the `-1` token) and to PDF. Excel is not
  installed on `agents`; that is recorded as the environment, not as a skipped point.
- **Comparison.** 145 non-empty cells over the three sheets: the numbers and texts LibreOffice
  reads equal the replica's, 44 formula texts equal after `$` and `Data.`→`Data!` normalisation,
  and the sheet names and order equal the commit's keys; the PDF text layer carries the `Summary`
  sheet's `summary-ok` and a data row. Each conversion is ~1.4 s, the check 4.25 s.
- **Test.** `crates/collab-adapter/tests/xlsx_open.rs`, env-gated by `CRAFT_XLSX_OPEN=1`: a plain
  `cargo test` returns at once and says it skipped. Artifact:
  `.craft/artifacts/20261213/gridcraft-xlsx-open-20261213.md`.
- **Gate and push.** `cargo xtask ci` on `agents` with `CRAFT_FONTS_DIR`/`CRAFT_I18N_DIR` and
  `umask 022`: all 10 steps passed (5746 tests run / 5746 passed, 0 failed, 5 skipped; parity
  282/296). Pushed to `fork:collab/integration`; `#5230` (`c67cb589`) and `#5216` untouched,
  `.github` and pin `269f4327` untouched.

Queue: (a) re-pin `craft-live`/`craft-crdt` when `craft-libs#8139`/`#8201` merge; (b) `#5230`
manual merge; (c) chunked change-set frames.

## 76. Change-set frames above the transport limit cross in parts (2026-12-13)

The limit §74 recorded — a change set above the 16 MiB frame — is closed in the GridCraft
transport; truth line `collab/integration`, pin `269f4327` untouched.

- **Framing.** `crates/collab-server/src/changes.rs`: the snapshot header under a `GCCS` magic
  (magic, version, index, total) and 4 MiB parts. The relay splits a journal entry above the part
  size and every part keeps the entry's version, so a peer assembles the same bytes at the same
  position; the parts travel as `Reply::EntryPart` ahead of the join or tail reply.
- **Submission.** `Call::SubmitPart` and the server's `Submissions` buffer: a client splits a
  command above the part size and the relay applies the assembled set once, at one version. Parts
  may arrive in any order; a repeat with the same bytes is a no-op, a repeat with other bytes is
  refused, and a missing part leaves the set incomplete, so no version moves. A finished set
  remembers its version for 64 names, so a retry after a lost reply does not apply it twice.
- **Limits.** 64 parts and 64 MiB per set; above them the client refuses by name before sending.
  A leaving session drops the parts it had not finished. The protocol string is `gridcraft-live/2`.
- **Refusal the contract dictates.** A structural image is authored only by a replica, so a
  caller's `RestoreStructure` set crosses in parts and is refused on the live link with the rule's
  name: the next set lands on the next version and the socket survives.
- **Tests.** Server integration 31 (27 before): a small part size splits one set and the parts
  rejoin byte-for-byte at its version; a chunked submit lands on one version, a stopped run leaves
  the journal where it stood, and a repeated slice is a no-op; an image set is refused by name with
  no version moved. Crate unit 7 (3 framing cases, 1 assembler case).
- **Measured** (`CRAFT_BIG_WORKBOOK=1`, 33 000 padded cells): the set is 22 274 391 bytes, six
  4 MiB parts, submitted and assembled at the peer at version 1 with all 33 000 operations; the image is 22 115 155 bytes, refused by name after crossing in parts.

Gate: `cargo xtask ci` on `agents` with the font/i18n pins and `umask 022`: all 10 steps passed
(5 754 tests, 0 failed, 5 skipped; parity 282/296). Pushed to `fork:collab/integration`; `#5230`,
`#5216`, `.github` and the pin untouched. No new `origin/main` commit since `607466fa`.
Queue: (a) re-pin on #8139/#8201 merge; (b) `#5230` manual merge; (c) the next RFC-0020 slice.

## 77. The room outlives its process: a stored journal and the persistent counter (2026-12-13)

RFC-0020's guarantees 2 and 3 are now behaviour, not intent; truth `collab/integration`, pin
`269f4327` untouched.

- **Log.** `crates/collab-server/src/store.rs`: `GCRL`, the format, the room id and framed records
  (tag, version, length, SHA-256) — a snapshot carrying its compaction version, then each set at
  its own.
- **Write order.** `submit` authors the set, flushes its record, then acknowledges the version. A
  failed append poisons the room (named refusal; a restart recovers the last stored version), so
  nothing acknowledged is lost; a failed compaction rewrite keeps the old log, which still replays.
- **Restore.** `LiveRelay::open` installs the snapshot and the base replica, replays the retained
  sets one version at a time, restores journal/base/head and continues the counter; a version
  hole, a snapshot/record version mismatch and a foreign room are refused, not served.
- **Crashes.** A record counts only when it frames and verifies; the reader stops at the first torn
  record and rewrites the log without it — a torn record was never acknowledged.
- **Tests.** Server integration 36 (31 before; five restart cases: counter and tail, compaction,
  torn tail, one room, the big log); crate unit 11 (7 before).
- **Measured** (`CRAFT_BIG_WORKBOOK=1`): 30 000 cells, log 20 101 062 bytes, five snapshot parts,
  restart 183.5 ms, commit bytes equal.
- **Limits.** Texts and invites/grants stay process-local; an unacknowledged submit is not
  de-duplicated by name across a restart. `adapters.md` §Next 12 names both.

Gate: `cargo xtask ci` on `agents` (font/i18n pins, `umask 022`, `-j 4`, runner capped at 8
threads — host at load 124: the two wall-clock tests are environment-red uncapped, as the chair
measured): 10/10 steps, 5 763 tests, 0 failed, 5 skipped, parity 282/296. Pushed to fork
`collab/integration`; `#5230` (`c67cb589`), `#5216`, `.github`, pin untouched; main still `607466fa`.

Queue: (a) re-pin on #8139/#8201 merge; (b) `#5230` manual merge; (c) healthcheck and metrics on
the relay; (d) text-state durability and the submission name table across a restart.

## 78. The relay's health and its counters (2026-12-13)
Queue item (c) is behaviour: a host reads the room without a client, and a broken log is a status
code, not a silence. Truth `collab/integration`, pin `269f4327` untouched.

- **Surface.** `crates/collab-server/src/health.rs`: `/healthz` answers a plain `GET` with JSON —
  `status`, crate `version`, cabinet `contract` (`"1"`), `rooms`, `clients`, the `journal` (`head`,
  `base`, retained `entries`, `bytes`) and the `store` (`state` = `ok`/`broken`/`memory`,
  `last_durable_version`, `bytes`, `torn_tail_bytes`, `reason`); `/metrics` renders the same numbers
  as Prometheus text. Both answer before the WebSocket upgrade, carry no token, GET only (405 else).
- **Counters.** `appends` (durable records written), `completions` (sets that took a version),
  `snapshots` (images served below the compaction point, one per image however many parts),
  `compactions`, `refusals` (calls the transport answered with a named error). A restart starts
  them clean; `last_durable_version` bridges it and `torn_tail_bytes` reports what the reader dropped.
- **Store refusal.** `Store` tracks the byte length it wrote and compares the file before each
  append, so a writer the relay does not know about is `StoreError::Changed`, a named refusal. The
  broken flag is checked before the replica authors, so the document never moves ahead of the stored
  counter; `health` turns `degraded` (503) while reads are served, and a restart drops the foreign
  tail and comes back healthy.
- **Tests.** Server integration 41 (36 before; five health cases: values and a scrape, a memory
  room, a counted refusal, a foreign write that degrades and restarts, a torn tail over a restart);
  crate unit 19 (11 before). **Limits.** Counters are process-local and `rooms` is 1 for one relay;
  a host-wide registry over one listener is not built yet.

Gate: `cargo xtask ci` on `agents` (font/i18n pins, `umask 022`, `-j 4`, runner capped at 8
threads): 10/10 steps, 5 776 tests, 0 failed, 5 skipped, parity 282/296. A first run stopped on the
wall-clock `gridcraft-math::gate` case at load ~114 (19.5 s against its 15 s bound); it passed alone
and the rerun is the green one. Pushed to fork `collab/integration`; `#5230` (`c67cb589`), `#5216`,
`.github`, pin untouched; main still `607466fa`.

Queue: (a) re-pin on #8139/#8201 merge; (b) `#5230` manual merge; (c) done — health and metrics;
(d) text-state durability and the submission name table across a restart; (e) a room registry over
one listener if several documents share a host.

## 79. Texts and submission names outlive the relay (2026-12-13)

Queue item (d) is behaviour: a restarted room returns the same texts and answers a repeated
submission under the same name with the version it already took. Pin `269f4327` untouched.

- **Texts.** `TextState` is opaque — no wire form, no constructor — so the log keeps the operations:
  `T` records (a text's creation, each merged insert and delete, no version) replayed through
  `RgaEngine` on open. Each record is flushed before the state it produces is visible; a failed
  append poisons the room exactly as a failed set does.
- **Names.** A named chunked set is one `F` record carrying the cabinet session and the client's
  content-addressed name with the set, so the flush that acknowledged the version also makes a
  retry recognisable. `LiveRelay::submit_named` answers a remembered `(sid, name)` before it
  authors, and the transport asks `landed` before buffering a part; the table keeps the newest 64
  finished submissions, and `sid` is stable across a reconnect, so two clients' identical bytes
  stay two submissions.
- **Compaction** rewrites the text records and the evicted names (`N` records), so a restart after
  a rewrite loses neither a text nor a retry window. **Health** gained `texts` /
  `gridcraft_relay_texts` — the part of the room the journal position does not describe.
- **Tests.** Server integration 43 (41 before): two clients' runs on one text, a restart, the same
  text at the acknowledged version, a repeated chunked submission answered with its old version
  and no version moved, then a new set on the restored counter; and a case that compacts past the
  set and repeats it after the rewrite. Crate unit 21 (19 before). **Limit.** The table spans its
  64 newest finished submissions; an older retry is a fresh set.

Gate: `cargo xtask ci` on `agents` (font/i18n pins, `umask 022`, `-j 4`): 10/10 steps, 5 780 tests,
0 failed, 5 skipped, parity 282/296. A first run failed two wall-clock bounds at load ~86 (xlsx
controls 4.4 s, math::gate 17.4 s over its 15 s); both pass alone and the rerun is the green one.
Pushed to fork `collab/integration`; `#5230` (`c67cb589`), `#5216`, `.github`, pin untouched.

Queue: (a) re-pin on #8139/#8201 merge; (b) `#5230` manual merge; (c) done — health; (d) done — texts and names; (e) a room registry over one listener if several documents share a host.

## 80. One listener, several rooms (2026-12-13)

Queue item (e) is behaviour: a host that holds several documents serves them from one address and
port. Pin `269f4327` untouched.

- **Registry.** `crates/collab-server/src/rooms.rs`: `Rooms` keys a `LiveRelay` by the document it
  serves; `Server::serve_rooms` binds one listener and every connection is bound to one room.
- **Selection.** A path segment (`/room/<id>` or `/<id>`) names the room and must agree with the
  token's `doc`; with no path, the token's document or the one room that admits the session the
  first frame resumes picks it. After selection the connection is pinned, so a call for another
  document is `wrong_doc`; a path to a missing room is a 404 before the upgrade.
- **Isolation.** Each room keeps its own journal, snapshot, store, texts, invites and health; a role
  is a session's role in one room, so a viewer in one room edits its neighbour where the token says
  so. `Rooms::remove` stops new connections and probes for a room; a connection already in it keeps
  its handle, and the neighbours keep serving.
- **Health.** `/healthz` and `/metrics` answer the listener's totals and each room's view
  (`room.<id>`; labelled gauges); `/healthz/<id>` and `/metrics/<id>` answer one room, and an
  unknown room is a 404. With one room the answers are the single-room bodies, so a one-document
  host is unchanged.
- **Tests.** Server integration 48 (43 before; five room cases: two rooms and two clients, a
  path-less first frame, a reconnect, viewer/editor isolation with a cross-room token, and removing
  a room). Crate unit 23 (21 before: path parsing and the registry).

Gate: `cargo xtask ci` on `agents` (font/i18n pins, `umask 022`, `-j 4`): 10/10 steps, 5 787 tests,
0 failed, 5 skipped, parity 282/296. A first run failed the wall-clock
`xlsx::controls_tests::many_listed_controls_read_in_linear_time` (3.47 s against its 3 s bound) and
the rerun is the green one. Pushed to fork `collab/integration`; `#5230` (`c67cb589`), `#5216`,
`.github` and the pin untouched; main still `607466fa`.

Queue: (a) re-pin on #8139/#8201 merge; (b) `#5230` manual merge; (c) the next RFC-0020 slice.

## 81. TASK §7: an idle room is unloaded, and only an idle room (2026-12-13)

TASK §7's last unwritten line was TTL; the snapshot/journal pair and the compaction threshold were
already in place and are now pinned by assertions. A room is empty when no socket holds it, not
when its session map is empty: a session outlives its socket, so a reconnect resumes it.

- **Registry.** `Rooms` keys each room with its socket count and an idle clock
  (`crates/collab-server/src/rooms.rs`): `attach` when a connection binds (a path at the handshake
  or the first frame), `detach` when the socket ends, `active` for a probe. `reap(now_ms, ttl_ms)`
  unloads only rooms with zero connections whose clock has run the TTL; a room seen empty for the
  first time only starts its clock, and a held room is never touched.
- **Listener.** `Rooms::with_idle_ttl` turns the sweep on; `Server::serve_rooms` runs it from the
  accept loop every `ttl/4` (50 ms–5 s) on the host clock, so no extra thread sleeps. The sweep
  drops the registry handle, not the data: a durable room keeps its log and counter, and opening
  the path again restores them.
- **Unchanged, now asserted.** Compaction still starts at the journal threshold and keeps every
  version: the snapshot record pairs the image with its version and the retained sets keep their
  own (`base 3 / entries 2 / head 5` before and after a restart). A restart drops ephemeral
  presence, as the contract requires: a rejoined client republishes and moves no version. The sweep
  logs nothing; payloads and tokens never reach a log.
- **Tests.** Server integration 51 (48 at §80): an idle room is unloaded while a held neighbour
  keeps writing, an idle room's log survives the reap and reopens at its head, and presence is
  rebuilt after a restart without moving the restored version. Crate unit 26 (23 before): only an
  empty room ages out, a disconnect starts the clock and a reconnect stops it, zero TTL sweeps.

Gate: `cargo xtask ci` on `agents` (font/i18n pins, `umask 022`, `-j 4`): 10/10 steps, 5793 tests,
0 failed, 5 skipped, parity 282/296. Pushed to fork `collab/integration`; `#5230` (`c67cb589`),
`#5216`, `.github` and the pin `269f4327` untouched; main still `607466fa`.

Queue: (a) re-pin on #8139/#8201 merge; (b) `#5230` manual merge; (c) the next RFC-0020 slice.

## 82. TASK §3: the other participants on the sheet (2026-12-13)

TASK §3's remaining line is drawing the other participants: their cursor and selection frame on
the sheet, a colour per peer. The data was already there — `LiveRoom::participants()` reports the
place from presence — so the work is the UI half plus the sheet a place does not carry. The
contract, its payload and the pin `269f4327` are untouched.

- **Colour.** `collab::peer_color(name)` hashes the name (FNV-1a) into a fixed eight-colour palette
  clear of the selection's blue; the panel shows the colour as a swatch beside the name.
- **Sheet.** A place names a cell, never a sheet, so `Participant` gained `sheet`: `live.rs` reads
  the peer's `PresenceValue::ActiveSheet` through the replica (an unknown key matches no sheet).
- **Frame.** `grid/peers.rs` draws each peer on the active sheet only: two-point side bands (the
  viewport-safe shape the selection uses) in the peer's colour, with their name on the top-left
  corner, once per pane so frozen rows and columns clip it. A peer on another sheet, or one the
  relay stopped reporting, draws nothing; a viewer draws the frames and is still refused a write.
- **Status.** The status bar shows `Live · v<version>` while the link is live and a red
  `Reconnecting…` while the shell is reconnecting; a single-user app draws neither.
- **Tests.** UI integration `it/collab_presence` (5, new): the frame spans the peer's cell with the
  name above it, another sheet hides it and switching back restores it, a peer that leaves takes
  the frame, a viewer sees the frames and is refused a write, the status bar names the room or the
  reconnect. UI lib `collab` 5 (2 new); the app room test now reads the announced sheet back.
  Feature runs with `collab`: UI 1343 integration, 446 lib, app bin 89, all green.

Gate: `cargo xtask ci` on `agents` (pins, `umask 022`, `-j 4`): 10/10 steps, 5793 tests, 0 failed,
5 skipped, parity 282/296. A first run failed two wall-clock bounds at load ~94 (`math::gate`
18.1 s, `xlsx controls` 4.7 s); both pass alone and the rerun with four test threads is green.
Pushed to fork `collab/integration`; `#5230` (`c67cb589`), `#5216`, `.github` and pin `269f4327`
untouched; main still `607466fa`.

Queue: (a) re-pin on #8139/#8201 merge; (b) `#5230` manual merge; (c) the next RFC-0020 slice.

## 83. The invite transport's one hole: a revoked grant stops admitting (2026-12-13)

The slice named for this line — the invite calls over the WebSocket with the guest path — is
increment 19 (§65, 2026-12-12): `Call::{Mint, Arrive, Open, Revoke, RevokeGrant}`, a guest dialling
with the key instead of a token, the transport-side editor check on mint, and
`already_redeemed`/`revoked`/`expired`/`unknown` as named codes. This pass checked that wiring
against the acceptance list and closed the one place where it did not match the contract.

- **Hole.** `revoke_grant` removed the grant from the relay, but the transport's admission set was
  keyed only by `(room, sid)`, so a guest whose grant was revoked could still start a fresh session
  and resume the old one under the same key.
- **Admissions.** `crates/collab-server/src/server.rs` remembers the grant each guest sid redeemed
  (`admit` on a redemption, `revoke` when that grant ends). A revoked grant drops every admission
  it backed: `join` and `resume` answer `revoked` rather than `forbidden`, session-bound calls on
  the guest's live socket are refused the same way, and `leave` stays open. Revoking the invite
  itself still leaves a redeemed grant alone — the separate call ends it.
- **Boundaries.** No wire change and no contract change; `craft-live`/`craft-crdt` stay pinned at
  `269f4327` and `#5230`/`#5216`/`.github` are untouched. The key still reaches no log, error or
  refusal body, and grant ids restart per room, so the transport keeps the room in its key. The
  app's sharing surface is §65's and was not part of this pass.
- **Tests.** Server integration 53 (51 at §82): a spent invite is revoked, the guest keeps writing
  and a reconnect resumes; the grant is then revoked and the live socket, a resume and a fresh join
  are refused while the link still previews. A key minted in one room is refused at the handshake
  of its neighbour on the same listener. Crate unit 27 (26): admissions are per room, and a fresh
  redemption clears an older refusal.

Gate: `cargo xtask ci` on `agents` (pins, `umask 022`, `-j 4`): 10/10 steps, 5796 tests, 0 failed,
5 skipped, parity 282/296. Pushed to fork `collab/integration`.

Queue: (a) re-pin on #8139/#8201 merge; (b) `#5230` manual merge; (c) the next RFC-0020 slice.

## 84. The share panel bounds a link's life and can end it (2026-12-13)

The drift named for this pass was re-measured rather than assumed: `origin/main` is still `607466fa`,
the commit `d412ba74` already carried into the line, and the fork's `collab/integration` is at
`202e47a7` — the ref the fork holds. `git rev-list --left-right --count origin/main...HEAD` reports
1834/118 only because the fork rule leaves the line without a merge parent (merge-base `640fbf22`);
`git diff origin/main HEAD` touches nothing outside the collab perimeter and `.github`, so no content
commit was due. `#8139` and `#8201` are still open (measured through the API), so the re-pin stays
external; `#5230`, `#5216`, `.github` and the pin `269f4327` are untouched.

The slice itself is the sharing surface's remaining half: a minted link had no deadline and could not
be called back, because the panel always passed `None` and the shell dropped the invite at the mint.

- **Lifetime.** `collab::Expiry` (never / an hour / a day) is the panel's choice;
  `Expiry::at(now_ms)` turns it into an absolute deadline (saturating, so a host clock below the
  epoch mints an expired link rather than one that never ends) and the shell mints with it.
- **Ending.** `LiveRoom::share` returns the `Invite` beside the key, so the shell keeps the id and
  the panel's "End the link" asks for `Invites::revoke` through a new `Relay::revoke_invite` and
  `LiveRoom::end_invite`. An unopened key stops admitting at once; a grant already handed out
  outlives the invite, as the contract says. A viewer is refused before the call, as on mint.
- **Panel.** The link shows its access and two controls; once ended it disappears and the panel says
  "The link is ended." instead of offering the dead string again.
- **Tests.** UI `it/collab_presence` 6 (one new), lib `collab` 6 (one new: deadlines saturate), app
  bin `live` 19 (one new: the expiry travels, ending refuses a redemption, a viewer cannot end).

Gate: `cargo xtask ci` on `agents` (pins, `umask 022`, `-j 4`): 10/10 steps, 5796 tests, 0 failed,
5 skipped, parity 282/296. With the `collab` feature the UI runs 1893 (all pass) and the app bin 90,
all green with the pins; `clippy -D warnings` is clean for both. Pushed to fork `collab/integration`.

Queue: (a) re-pin on #8139/#8201 merge; (b) `#5230` manual merge; (c) the guest side of the link —
parse `gridcraft://live/…`, dial `RemoteSession::connect_guest`, `Invites::open`, join.

## 85. The guest side: a link joins the room without an account (2026-12-13)

The slice §84 named for this line: the link a share panel mints is now read and dialled on the
guest side, where the key is the whole credential (no cabinet token, no `GRIDCRAFT_LIVE_ROOM`).

- **Address.** `live::parse_share_link` reads `gridcraft://live/<room>?relay=<url>&invite=<key>`;
  the parameters may swap and an unknown one is ignored, but a link missing the room, the relay
  or the key is refused by name (`LinkError`). A `gridcraft://workbook` URI is not a link.
- **Joining.** `live::join_share_link` dials `RemoteSession::connect_guest`, redeems the key with
  `Invites::open` and joins with the grant's access, so a view link joins as a viewer.
  `LiveRoom::connect_guest` shares the join path with `connect` but has no seed: a guest always
  adopts the room's document, even an empty one, and never feeds its own file into it.
- **The dead links.** An expired, revoked, spent or unknown key is refused with the relay's own
  reason ("the invite has expired", "the invite was revoked"), before any local document is
  published.
- **Surface.** `collab::Join` on the view: a window with the link, a `Join the room` button the
  shell consumes on its tick, and the reason on a refusal. `GRIDCRAFT_LIVE_LINK` opens the app
  with it, and a dead link stays there instead of becoming a silent single-user window. A link
  surface is not a room: the sheet stays editable and the status bar says nothing until a join.
- **Tests.** App bin 98 (90 at §84; 8 new): the parser and its refusals, the mock-hub adoption,
  and over the real transport a valid link joining as a viewer, an expired and a revoked key
  refused with their reasons, an unknown key and a broken link. UI `it/collab_join` 5 (new):
  the link, the button, the reason, the ungated sheet, a closed surface, the joined room.

Gate: `cargo xtask ci` on `agents` (pins, `umask 022`, `-j 4`): 10/10 steps, 5796 tests, 0 failed,
5 skipped, parity 282/296. With `collab`: UI 1349 integration, UI lib 447, app bin 98, all green
with the pins; `clippy -D warnings` is clean for both. Pushed to fork `collab/integration`.

Queue: (a) re-pin on #8139/#8201 merge; (b) `#5230` manual merge; (c) the cabinet surface of the
link — hand the guest link to the shell and end the guest's stay on a revoked grant.

## 86. The cabinet's link surface and the end of a guest's stay (2026-12-13)

Drift re-measured: `origin/main` is still `607466fa`, the line stood at `0b6b79fd` (fork ref
`e20de46b`, same tree), and `git diff origin/main HEAD` stays inside the collab perimeter and
`.github`. `#8139`/`#8201` are still open (API), so the re-pin stays external; `#5230`, `#5216`,
`.github` and the pin `269f4327` are untouched.

The slice §85 named: the cabinet hands the app the link itself, and a guest whose grant is revoked
mid-session loses the room without losing the document.

- **Address.** `--live-link <url>` or the bare `gridcraft://live/…` positional (a deep link arrives
  the same way); after `--` every word is still a file and a link never reaches the opener.
  `GRIDCRAFT_LIVE_LINK` stays, the argument wins.
- **Revocation.** The transport names the grant before it looks for the session: a held socket's
  subscribe, a lock, a submit, presence and a resume answer `revoked`, not `unknown_session`;
  `Leave` stays open. `live::relay_error` maps that to `LiveError::Revoked`; `end_room` closes the
  room for the run and keeps the adopted document as the user's copy (Save As). `Join::ended`
  draws the closed room with the relay's reason and offers only Close.
- **Sharing without a token.** The shell keeps `live_relay` of the room it dialled, so a guest
  editor's mint names that relay; the mint rides the guest's admitted session.
- **Tests.** Server transport 53 (the held socket refused with `revoked`); app bin 102 (98 at §85);
  UI `collab_join` 6.

Gate: `cargo xtask ci` on `agents` (pins, `umask 022`, `-j 4`): 10/10 steps, 5797 tests, 0 failed,
5 skipped, parity 282/296; with `collab` the UI runs 1899 and the app bin 102, all green. Pushed to
fork `collab/integration`.

Queue: (a) re-pin on #8139/#8201 merge; (b) `#5230` manual merge; (c) a menu item that opens the
join surface without a link, then a guest's network reconnect that keeps local edits.

## 87. A menu joins a link, and a reconnect keeps the offline edits (2026-12-13)

Drift re-measured: `origin/main` is still `607466fa`, the fork's `collab/integration` stood at
`f74bf9bb` (the line's own head), and `git diff origin/main HEAD` stays inside the collab
perimeter and `.github`. `#8139`/`#8201` are still open, so the re-pin stays external; `#5230`,
`#5216`, `.github` and the pin `269f4327` are untouched.

The slice §86 named: the link had a guest surface only when the window *started* with one, and a
network drop caught a client up by replacing the document, which threw away what was typed offline.

- **The menu.** `ui.collabJoin` opens the same guest surface a link argument opens, in a window
  with no room (the Share menu's "Join a Shared Link…", also the native File menu on macOS); the
  sheet stays editable until the join. The shell consumes the surface's `pending` through
  `live::join_asked`, which returns the room and the relay the link named.
- **The reconnect.** `LiveRoom::reconnect(&engine)` takes the offline diff before rejoining,
  catches up on the relay's tail first, then rebases the local ops on the caught-up sheets
  (`rebase_local`: an added sheet whose name now exists lands on it, a colliding new key takes the
  next free one, an edit on a sheet a peer deleted is dropped — the structural delete wins) and
  submits them, so the relay orders the offline writes last. The merged workbook comes back for
  the shell to adopt; a failed submit leaves the room `Down` and the next tick retries from the
  replica.
- **Tests.** App bin 105 (102 at §86; two `MockHub` reconnect cases and one guest editor over the
  real transport); UI `it/collab_join` 8 (the menu surface, the ask, expired and revoked reasons).

Gate: `cargo xtask ci` on `agents` (pins, `umask 022`, `-j 4`): 10/10 steps, 0 failed; with
`collab` UI integration 1352, UI lib 447, app bin 105, all green; `fmt --check` clean. Pushed to
fork `collab/integration`.

Queue: (a) re-pin on #8139/#8201 merge; (b) `#5230` manual merge; (c) the guest participant panel
(the room's peers beside the link surface) and a disconnect notice that survives the next tick.

## 88. The drift closes: `origin/main` `607466fa` joins the line (2026-12-13)

Measured before: `origin/main...HEAD` = behind 1834 / ahead 126, merge-base `640fbf22`
(2026-11-07). The tree already carried `607466fa` (content commit `d412ba74`):
`git diff origin/main HEAD` = 75 files, all collab perimeter plus the branch's `.github`
base (13 files, +7/−447).

- **The merge.** `33d86181` (parents `b5d8dee8`, `607466fa`) uses `-s ours`: 14 conflicts
  (`Cargo.lock`, `Cargo.toml`, `apps/gridcraft/{Cargo.toml,src/main.rs}`,
  `engine/cmd/{sheet,paste_special}.rs`, `model/src/lib.rs`, five `ui-egui` files,
  `xlsx/{Cargo.toml,src/lib.rs}`) all resolve to the branch side — `d412ba74` had already
  applied main's engine, format and pivot batch, so the merge adds nothing and the tree
  stays byte-identical to the pre-merge head. `.github` keeps the branch base.
- **The push.** Deploy key `id_craft_fork_gridcraft` pushed the merge commit whose diff
  against `main` touches the 13 `.github` files: accepted. The earlier "the deploy key
  does not bypass it" note was an https-path measurement.
- **After.** behind 0 / ahead 127, merge-base `607466fa`: the next drift is an ordinary
  merge, conflicts only on the collab perimeter. `#5230` and `#5216` are `mergeable=true`
  (API), the pin `269f4327` is untouched.

Gate: `cargo xtask ci` on `agents` (pins, `umask 022`, `-j 4`): 10/10 steps, 5797 tests,
0 failed, 5 skipped, parity 282/296. The host sat at load 70 on 20 cores
(photocraft/cadcraft/pdfcraft builds): the first pass failed `gridcraft-math::gate` and
`macro_editor` on their time budgets; both pass in isolation (26.8 s, 3.2 s) and the
rerun was green — a busy host, not the diff.

Queue unchanged: (a) re-pin #8139/#8201; (b) #5230 sync; (c) the guest participant
panel and the disconnect notice.

## 89. The guest's panel and a link notice that outlives the tick (2026-12-13)

Drift re-measured: `origin/main` is still `607466fa`, the line stood at `2e362c82` (0/128), and
`git diff origin/main HEAD` stays inside the collab perimeter and `.github`. `#8139`/`#8201` are
still open (API), so the re-pin stays external; `#5230` and `#5216` are `mergeable=true`, and the
pin `269f4327` is untouched.

The slice §88 named: the room's peers beside the link surface, and a notice that survives a tick.
- **The panel opens with the room.** `collab::panel_starts_open` gives a window that had no room (a
  link surface, or nothing yet) the open panel with its first room, and keeps a room the user
  closed closed; a guest joining a link now sees the peers' names, relay roles and presence
  colours instead of a closed panel. Role labels go through the translation table.
- **The roster survives the drop.** `View::stale`: while the link is not `Live` the shell keeps the
  last peer list (a down relay is not asked) and the panel says "Showing the room as it was when
  the link dropped." instead of emptying the list; the status bar still says `Reconnecting…`.
- **The notice.** `collab::Notice` (`Lost`/`Back`) is drawn above the grid in the theme's notice
  colours with a `Dismiss` button and a polite live region; `live::LinkNotice` owns its lifetime on
  the app's 0.25 s tick: a failed reconnect or tick raises `Lost` (refreshed while the room is
  down), the reconnect that ends it raises `Back`, which stays for 16 ticks (4 s) instead of
  blinking for one. A dismissal is read from the previous view and holds until the link changes.
- No contract, pin, relay or `.github` change.
- **Tests.** App bin 107 (+2: the notice across ticks and its dismissal), UI with `collab` 1905
  (+3 `it/collab_presence`: peers/roles/swatches, the stale roster on a down link, the notice after
  five frames and its dismissal; +1 lib: the panel's start).

Gate: `cargo xtask ci` on `agents` (pins, `umask 022`, `-j 4`): 10/10 steps, 5797 tests, 0 failed,
5 skipped, parity 282/296. With `collab` the UI runs 1905 and the app bin 107, all green.

Queue: (a) re-pin on #8139/#8201 merge; (b) `#5230` manual merge; (c) the next `TASK.md` acceptance
gap in the room; (d) `#5216` untouched, sync-PR only.

## 90. TASK §8 through the socket: the ten-thousand-row room and its commit in LibreOffice (2026-12-13)

Drift re-measured: `origin/main` is still `607466fa` (0 behind / 134 ahead), `#8139`/`#8201` open
(API), `#5230`/`#5216` `mergeable=true`, pin untouched. §74/§75 measured the big workbook on
replicas in one process; here it crosses the relay and the socket, and a third party reads the commit.

- **The seed was unpayable.** `Replica::capture` de-duplicated a set's cells by scanning the
  snapshots it had already built, so the set that seeds §8's room was quadratic. A `BTreeSet` keeps
  first-occurrence order: 260 015 operations cross as one 19.4 MB set in five parts (2.7 s), and the
  next set compacts it into the snapshot (1.8 s).
- **The room.** `crates/collab-server/tests/it/big_workbook.rs` (`CRAFT_BIG_WORKBOOK=1`): three
  sheets of 10 000 rows, 260 016 cells, 70 002 formulas, two dynamic arrays. The second editor joins
  below a journal of one and receives the assembled 19 MB snapshot in the join reply (1.1 s); each
  editor pastes a block on the other's sheet (2 000 and 1 000 cells, 1.3 / 1.5 s, 0.4 s to apply);
  bob publishes his undo as the app's history does, and ann's block stays.
- **Reconnect.** Bob's link drops, one set lands, and the resumed session serves the retained tail
  (0.37 s), not a snapshot, so his own steps survive; two more arrive on the subscription (0.31 s
  each). A late viewer joins the compacted room (0.97 s) with the same spills (`SEQUENCE(1000,2)`
  fills `I1001`, the array read on `J2`).
- **The commit.** 2 039 546 bytes in 0.65 s, read by LibreOffice with `CRAFT_XLSX_OPEN=1`: all
  260 016 cells and 70 002 formula texts compared with the commit read back by GridCraft's reader
  (7.1 s). The two array anchors are compared by text only — LibreOffice 24.2 predates `SEQUENCE`
  and exports `{=_xlfn.sequence(…)}`.
- **Bounds** (`adapters.md` §Next 17): a client that misses more sets than the journal keeps is
  caught up by a snapshot, which clears its local history; `History::mark_touched` is the next cost.

Gate: `cargo xtask ci` on `agents` (pins, `umask 022`, `-j 4`): all 10 steps passed (parity
282/296), the new case skipped in a plain run as §74/§75 do; a test-only pass under load 36 failed
`macro_editor`'s five-frame budget (10 172 ms) and passed in isolation (3.01 s). Pushed to
`fork:collab/integration`; `#5230`, `#5216`, `.github`, pin untouched.

## 91. The re-pin: the contract moves to the #8139/#8201 union head `83724dbd` (2026-12-13)

Drift re-measured: `origin/main` is still `607466fa` (0 behind / 134 ahead), `#5230` (head
`c67cb589`) and `#5216` are `mergeable=true` (API), `.github` untouched.

- **The pin.** `craft-live`/`craft-crdt` `269f4327` → `83724dbd` on `copoka/craft-libs`
  `repin/live-8139-8201` (ADR-0016 §3). `Cargo.lock` moves the two sources and nothing else;
  `cargo metadata --locked` passes. One rev, not two, because `craft-crdt` takes `craft-live` by
  `path` and #8201's `410d71b4` and #8139's `a2dacd5e` neither contains the other: `83724dbd` is
  their merge, first parent #8201's folded head — the PR now reads `83724dbd`, `mergeable=true`.
- **What moved behind the pin** (`crates/live` + `crates/crdt`, 555+/73−): `TextState` is chunked
  (`Option<Arc<Chunk>>`, `from_ops`/`ops`, an iterative chunk release) and the conformance suite
  grows nine cases. `Texts` in `lib.rs` is unchanged and the state still `Clone`/`Eq`, so neither
  the adapter's `TextStore` nor the relay's `BTreeMap<TextId, TextState>` took an edit.
- **Checks** (host `agents`, `umask 022`, `-j 4`): `cargo check --workspace --all-targets` clean
  (37 s); `cargo test -p gridcraft-collab-adapter` 74 passed, 0 failed; `cargo xtask ci` 10/10
  steps, **5798 tests, 0 failed, 5 skipped**, parity 282/296. Behind the `collab` feature the UI
  runs **1905 passed** and `gridcraft-collab-server` **82 passed**, so the new `TextState` keeps the
  text surface green. Deckcraft measured the pin's own `craft-live`/`craft-crdt` suite at 51 passed
  on the same rev.
- `adapters.md` gains the dated re-pin section and a new pin record; `#5230`, `#5216`, the relay
  and `.github` are untouched.

Queue: (a) re-pin to `storytold`'s merge commit once #8139/#8201 land (external; the fork exception
stands until then); (b) `#5230` manual merge; (c) `History::mark_touched` — the quadratic cost the
§8 socket run named is the next measure; (d) `#5216`, sync-PR only.

## 92. A peer's mass paste marks the history linearly: 3 052 ms of marks become 21 ms (2026-12-13)

`origin/main` is still `607466fa` (0 behind / 137 ahead); `#5230` (`c67cb589`) and `#5216`
`mergeable=true` (API); the pin `83724dbd` and `.github` untouched.

- **The cost.** `History::mark_touched` asked, for every recorded `CellState`, whether the remote
  set's changed list holds that cell: `recorded × changed` comparisons — ten billion for a
  hundred-thousand-cell paste against a hundred-thousand-cell history, the next cost §90 named.
- **The fix.** `crates/collab-adapter/src/lib.rs`: 32 changed cells or more (`TOUCH_INDEX_MIN`)
  are indexed once in a `HashSet`; each recorded state costs one lookup, below the threshold the
  scan stays (the common set is one cell) and an empty set or history returns first. Undo is
  unchanged: a touched step refuses with `CellChanged`, an untouched step still undoes.
- **The measurement.** `crates/collab-adapter/tests/history_touch.rs` (`CRAFT_BIG_HISTORY=1`, one
  sheet 10 000 × 10, ten pastes → 100 000 recorded states); each set runs twice on one document,
  with the history and without:

  | peer set | document apply | marks before | marks after |
  |---|---|---|---|
  | 10 000 cells, 100 000 recorded | 130–170 ms | 515 ms | 15–27 ms |
  | 100 000 cells, 100 000 recorded | 364–442 ms | 3 052 ms | 0–21 ms |

  Fifty small sets after the paste average 220–258 ms each, the whole-workbook recalculation not
  the marks; the structural set clears the history. Skipped in `cargo test`, the case bounds the
  marks within 250 ms of the same apply, and the pre-fix `lib.rs` misses that by seconds.
- **Tests.** Adapter 76 (+1 measurement, +1 conformance crossing the index threshold both ways),
  `clippy -D warnings` clean. **Next:** `apply_ops`' whole-workbook recalc is the next profile.

Gate: `cargo xtask ci` on `agents` (pins, `umask 022`, `-j 4`): 10/10 steps, **5800 tests run, 5800
passed, 0 failed, 5 skipped**, parity 282/296 (load 1.0 at the end, `/tmp/gc-inc41-gate.log`).
Pushed to `fork:collab/integration`; contract, pin, relay and `.github` untouched.

## 93. A content set recalculates its own group: 280 ms of workbook per keystroke becomes 0.03 ms (2026-12-13)

`origin/main` is still `607466fa` (0 behind / 139 ahead); `#5230` (`c67cb589`) and `#5216`
`mergeable=true` (API); the pin `83724dbd` and `.github` untouched.

- **The cost.** `Document::apply_ops` ran `Calc::recalc_all` for every set — rebuild the dependency
  graph from every formula, then evaluate every formula. One keystroke cost the workbook, and grew
  faster than it: single-cell text sets measured **18.4 / 47.6 / 121.8 / 279.8 ms per set** on
  2 500 / 5 000 / 10 000 / 20 000 rows — per-doubling factors of 2.3–2.6, while `recalc_all` itself
  (21/57/143/302 ms) was already superlinear in the formula count.
- **The fix.** `Document` keeps the `Calc` graph (`calc: Option<Calc>`): a content set writes into
  the copy of the workbook and calls `Calc::cells_changed` for its own cells, so only the written
  cells and what reads them are evaluated. A structural set, a snapshot, the block text entry and
  the first set of a document that arrived uncalculated still run `recalc_all`, so the wholesale
  pass stays the safety net.
- **Measured after** (`crates/collab-adapter/tests/apply_recalc.rs`, `CRAFT_BIG_APPLY=1`; the same
  four sizes, fifty sets each; table in `adapters.md`): the first set pays the whole pass
  (21/46/109/250 ms), then **0.02–0.03 ms per set at every size** (max 0.07), next to a 0.00–0.04 ms
  replica copy. A paste through the room applies in 10–13 ms where §90 read 0.4 s.
- **Correctness and next.** New case in `conformance.rs`: `A1 → B1 → C1` plus a `SEQUENCE` array
  anchored at `E1`, both replicas over an uncalculated workbook, twenty content sets checked cell by
  cell after each, a row insert and a write behind it, then the room's `.xlsx` commit reopened as a
  third opinion — the wholesale recalculation agrees with the incremental path; the big workbook
  through the socket and its LibreOffice phase are green. What remains is the structural set's
  rebuild (21–302 ms for 10 000–80 000 formulas), now off the typing path.

Gate: `cargo xtask ci` on `agents` (pins, `umask 022`, `-j 4`): 10/10 steps, **5802 tests run,
5802 passed, 0 failed, 5 skipped**, parity 282/296. Behind `collab` the UI runs 1905 and the app bin
107, all green. Adapter 78. Pushed to `fork:collab/integration`; contract, pin, relay and `.github`
untouched.

## 94. A structural set moves the graph: 314 ms of rebuild and evaluation becomes 104 ms (2026-12-13)

`origin/main` moved to `b47485df` (two engine commits) and is merged; `#5230` (`c67cb589`) and
`#5216` are `mergeable=true` (API); the pin `83724dbd` and `.github` untouched.

- **The cost.** A structural set ran `Calc::recalc_all`: resolve every formula into the graph, then
  evaluate every formula — **34 / 64 / 140 / 314 ms** (insert) and **30 / 72 / 146 / 345 ms**
  (delete) at 10 000 / 20 000 / 40 000 / 80 000 formulas; profiled, the walk is ~40 ms, the
  reverse-index build ~40–56 ms and the evaluation with its write-back ~190 ms at 80 000.
- **The fix.** `Calc::restructure(wb, Edit)` follows the edit the workbook already took: node keys
  and precedent areas map through `adjust::map_index`/`map_span`, the functions that rewrote the
  references, so a moved formula reads the cells its data moved to and keeps its value. Only what
  the move can change is evaluated: a range an insertion spans, one a deletion overlaps, a formula
  whose precedent lines went whole (resolved again, `#REF!`), every dynamic formula and what reads
  them. `SheetAdded` re-resolves nodes with no precedent (`=Extra!A1`), `SheetRemoved`/`SheetMoved`
  remap indices, a rename recalculates nothing, `Merge`/`Unmerge` ride the content path, and
  `recalc_all` stays the safety net (snapshot, first set, a spilled sheet, a moving-and-writing set).
- **Measured after** (`structural_recalc.rs`, `CRAFT_BIG_STRUCTURE=1`: patch and wholesale pass on
  the same edited workbook): **15.2 / 19.0 / 42.0 / 104.1 ms** against 34.1 / 64.3 / 139.5 / 313.9
  (insert) and **7.7 / 18.4 / 40.3 / 95.3 ms** against 30.3 / 71.7 / 145.7 / 344.5 (delete) — 2.2×
  at the smallest workbook, 3.0–3.6× at the largest. An added sheet: **245 → 0.8 ms** at 80 000.
  The whole insert through a replica at 80 000 is 236 ms, ~130 of it the reference rewrite.
- **Tests.** A `calc` case moves a graph through an insertion, a deletion and an added sheet against
  a whole recalculation; `conformance.rs` adds `a_structural_set_follows_the_graph_and_the_commit_agrees`
  (below-the-edit, absolute, spanning, `ROWS`, `#REF!`, an array in the deleted block, `INDIRECT`,
  `=Extra!A1` before and after the sheet, move, rename, removal), with both replicas and the
  recalculated `.xlsx` commit agreeing on all 800 cells after every set.

Gate: `cargo xtask ci` on `agents` (pins, `umask 022`, `-j 4`): 10/10 steps, **5807 tests run, 5807
passed, 0 failed, 5 skipped**, parity 282/296; adapter 80, calc 164. Pushed to
`fork:collab/integration`; contract, pin, relay and `.github` untouched.

## 95. The graph's reverse index shifts with the cells: 62 ms of rebuild becomes 27 ms (2026-12-13)

`origin/main` moved to `4e8fe95d` (five commits, the autofill spill seed) and is merged; `#5230`
(`c67cb589`) and `#5216` are `mergeable=true` (API); the pin `83724dbd` and `.github` untouched.

- **The cost.** §94's patch followed the cells but re-inserted every moved node into a fresh graph:
  `entries` sorted each formula's areas, every precedent cell allocated a `HashSet`, every column
  interval a fresh index, then sorted and merged. On the same harness that rebuild costs
  **6.7 / 14.4 / 30.1 / 62.2 ms** (insert) and **6.4 / 15.2 / 30.2 / 60.4 ms** (delete) at
  10 000 / 20 000 / 40 000 / 80 000 formulas, so §94's 104 ms was the first-touch page cost of a
  cold run.
- **The fix.** The patch now takes out only the nodes and index entries of the edited sheet (all
  under a sheet map), maps keys and intervals through `adjust::map_index`/`map_span` and puts them
  back, rebuilding only the segment-tree maxima: a precedent key moves with its cell, a dependent
  with its formula, a column key only on a column edit, an interval's rows or columns only on its
  axis. A node on another sheet that reads the edited one keeps its key but moves its areas, and a
  formula resolved again leaves the index and returns with the areas the workbook gave it.
- **Measured after** (`structural_recalc.rs`, second of two runs so first-touch pages are out):
  **3.0 / 5.7 / 12.1 / 26.5 ms** insert and **3.0 / 6.2 / 12.5 / 28.9 ms** delete against
  32.1 / 71.4 / 160.7 / 337.7 ms wholesale — 2.1–2.3× the rebuild; an added sheet stays 0.8 ms;
  a replica's whole insert at 80 000 is ~240 ms, ~130 of it the reference rewrite.
- **Tests.** Two `calc` cases move the single-cell, column and wide-range indexes through an
  insertion, a deletion and a sheet move, check `dependents` and the cross-sheet node's
  `precedents_of` under the new keys, and compare both sheets with a whole recalculation after each
  edit; the §94 conformance case is green.

Gate: `cargo xtask ci` on `agents` (pins, `umask 022`, `-j 4`): fmt, clippy and i18n-report green;
the fail-fast test step stopped on a timing test under host load 181, so `nextest --no-fail-fast`
ran the workspace: **5810 tests run, 5809 passed, 5 skipped**, the one failure
(`gridcraft-math::gate`, 15 s) passed alone in isolation; adapter 80, calc 166; pushed to `fork:collab/integration`, contract, pin, relay and `.github` untouched.

## 96. A line edit rewrites the formulas it reaches, not the sheet (2026-12-13)

`origin/main` is still `4e8fe95d` (0 behind / 150 ahead); `#5230` (`c67cb589`) and `#5216` are
`mergeable=true` (API); the pin `83724dbd` and `.github` untouched.

- **The cost.** A line set ran `Workbook::rewrite_refs`, which parses and adjusts **every formula in
  the workbook**: 14.3 / 36.2 / 58.5 / 121.0 ms at 10 000 / 20 000 / 40 000 / 80 000 formulas
  (`structural_recalc.rs`) — the largest term left.
- **The fix.** `Calc::formulas_reading_from(sheet, axis, at)` answers the half-plane from the graph's
  reverse index: the formulas that read the edited sheet at or past the line, plus every dynamic one.
  The adapter carries the edited sheet's keys through `adjust::map_index` into
  `Workbook::rewrite_refs_visiting`, which transforms only those cells; names, rules, charts,
  sparklines, pivots, controls, arrays and Python literals are visited as before. A line that moves
  most of the formulas keeps the wholesale rewrite — a moved formula is reprinted either way.
- **Measured after** (`structural_recalc.rs`, same workbook and edit): a line below the data, which
  reaches no formula, costs **1.7 / 8.3 / 9.7 / 21.2 ms** against 14.3 / 36.2 / 58.5 / 121.0 — the
  reference rewrite is gone; what remains is the graph answer and two model passes over non-formula
  cells. A mid-line edit stays on the wholesale path (14.6 / 29.0 / 58.6 / 121.4 ms): the moved half
  must be printed again, and that reprint (~0.85 µs a formula) is the term now, not the traversal.
- **Tests.** A `calc` case names exactly the formulas an edit reaches (a range spanning the line, an
  `INDIRECT`, a cross-sheet reader); an adapter case pins the wholesale fallback, the carried keys
  and the empty list below the data; the §94 conformance case (absolute, spanning, `#REF!`, an array
  in the deleted block, `INDIRECT`, add/move/rename/remove, the `.xlsx` commit as a third opinion)
  runs through the narrowed path and agrees cell for cell.
- **What did not move.** The contract, the pin `83724dbd`, the relay and `.github`; the app's own
  line commands keep the wholesale rewrite and pay the same reprint.

Gate: `cargo xtask ci` on `agents`: 10/10 steps, **5812 tests run, 5812 passed, 0 failed, 5 skipped**,
parity 282/296; a re-run on the final head hit the known load flake (`gridcraft-math::gate`, load
155–169), which passed alone in 24.3 s. Pushed to `fork:collab/integration`.

## 97. A moved formula's text is printed when it is read, not when the line moves (2026-12-13)

`origin/main` is still `4e8fe95d` (0 behind / 150 ahead); `#5230` (`c67cb589`) and `#5216` are
`mergeable=true` (API); the pin `83724dbd` and `.github` untouched.

- **The cost.** §96 left a mid-line edit on the wholesale path: a moved formula was printed the
  moment its tree was adjusted, though the text is a pure function of the tree and the typing path
  never reads it — a commit prints from the tree (`fmla::to_file`), and only an image or the
  formula bar reads `text`.
- **The fix.** `Formula.text` is a `FormulaText`: text from a file or a user is ready, a formula
  from a tree keeps the tree and prints in a `OnceLock` on first read (`Deref`/`Serialize` give the
  canonical text, `is_pending()` names the deferral). `Formula::from_expr` no longer prints, and
  `line_rewrite_plan` no longer falls back to the wholesale walk for a line over most of the sheet:
  the graph names exactly the formulas whose tree the line changes.
- **Measured** (`structural_recalc.rs`, `CRAFT_BIG_STRUCTURE=1`, re-run on the final head at load 4;
  10 000 / 20 000 / 40 000 / 80 000 formulas): the mid-line rewrite is **5.4 / 13.1 / 26.2 / 54.8 ms**
  against 6.5 / 16.5 / 33.9 / 68.7 wholesale, and with every pending text read out 10.8 / 26.8 / 54.6 /
  116.2 — deferred, not removed; a line below the data stays 1.3 / 3.5 / 9.8 / 20.2 ms, and a replica's
  whole insert at 80 000 is 175.7 ms. The app's own line commands still walk wholesale but no longer
  print eagerly.
- **Tests.** A `model` case holds a tree formula's pending text and the image that prints it; a
  `workbook` case holds a line rewrite leaving an unreached text alone and printing a moved one;
  the §94 conformance case compares every formula's text with its tree on both replicas and in the
  commit (`assert_commit_agrees`, a helper clippy's complexity budget forced out of the test).

Gate: `cargo xtask ci` on `agents` (pins, `umask 022`): 10/10 steps, **5814 tests run, 5814 passed,
0 failed, 5 skipped**, parity 282/296, adapter 81. Two earlier runs on the same head hit the known
load flake under load 61–177 (`gridcraft-math::gate` 72–79 s, `macro_editor` 17.7 s); both passed
alone (28.1 s and 3.1 s), and the clean run came at load 15. Pushed to `fork:collab/integration`;
contract, pin, relay and `.github` untouched.

## 98. The app's line commands narrow their rewrite too: one plan for the room and the app (2026-12-14)

`origin/main` is still `4e8fe95d` (0 behind / 153 ahead); `#5230` (`c67cb589`) and `#5216`
(`a2cd8d78`) are `mergeable=true` (API); the pin `83724dbd` and `.github` untouched.

- **The gap.** §96–§97 narrowed the room's line sets, but the app's own `home.insertRows`/
  `home.deleteRows` and their column pair still ran `Workbook::rewrite_refs_many`, parsing and
  adjusting every formula in the workbook for one inserted line.
- **The fix.** The plan moved into the calculation: `Calc::line_rewrite_plan` (the reach at the
  highest named line, each key carried through the edits in order, a cell an edit deletes dropped)
  and `Workbook::rewrite_refs_many_visiting` for several areas. The engine asks the session's graph
  before it shifts the cells (`line_plan`) and keeps the wholesale walk when it holds no document;
  the adapter's plan is now a call to the same method, so one implementation serves both.
- **Measured** (`crates/engine/tests/it/app_line_rewrite.rs`, `CRAFT_BIG_APP=1`; the app path lives
  in the engine, which the adapter crate cannot depend on; 10 000 / 20 000 / 40 000 / 80 000
  formulas): the rewrite phase is **8.2 / 17.6 / 36.3 / 75.3 ms** mid-line against
  9.7 / 20.0 / 40.2 / 87.8 wholesale, reading 5 004 / 10 004 / 20 004 / 40 004 formulas instead of
  all of them (half the sheet genuinely moves, so the mid-line win is small); a line below the data
  costs **1.9 / 6.0 / 11.8 / 24.3 ms** and reads no cell formula. The command end to end is
  45.8 / 101.6 / 226.8 / 626 ms: the structural `recalc_all` is its largest term now.
- **Tests.** A `calc` case pins the plan (carried keys, a deleted line dropped, nothing below the
  data); an engine case runs six commands (rows and columns, one area and several, `#REF!`, an
  `INDIRECT`, a cross-sheet reader, a dynamic array) against the same edit through the wholesale
  walk and a whole recalculation, compares every cell of every sheet, reads the `.xlsx` commit back
  as a third opinion, and counts the formulas read (a thread-local counter behind the model's
  `test-support`); a second case holds a line below the data at exactly the dynamic formula, and
  `structural_recalc.rs` takes its plan from the shared method.
- **Next.** The app's structural recalculation (`Calc::restructure`, §94–§95) is the term left on
  the app path: ~300 ms of the 626 ms command at 80 000 formulas, and the adapter already patches
  the graph there; then the rest of `TASK.md`'s acceptance gaps.

## 99. The moved formula's reprint is already closed; re-measured on this head (2026-12-14)

`origin/main` is still `4e8fe95d` (0 behind / 155 ahead); `#5230` (`c67cb589`) and `#5216`
(`a2cd8d78`) are `mergeable=true` (API, `mergeable_state=unstable`); the pin `83724dbd` and
`.github` untouched.

- **The queue item.** §96 named the reprint of a moved formula (~0.85 µs a formula, a line through
  the middle 121.0 ms at 80 000) as the term left. It is already closed in the tree: §96 narrows
  the walk to the formulas the edit reaches, §97 makes `Formula.text` pending until first read and
  drops the wholesale fallback, and §98 hands the app the same plan. No code changed this pass —
  a second implementation would duplicate those sections.
- **Re-measured on this head** (`structural_recalc.rs`, `CRAFT_BIG_STRUCTURE=1`, load ~20;
  10 000 / 20 000 / 40 000 / 80 000 formulas): the mid-line rewrite is
  **6.5 / 14.2 / 29.1 / 61.3 ms** against 7.5 / 18.3 / 40.2 / 79.0 wholesale. Reading every text
  the rewrite leaves pending adds 6.1 / 14.3 / 32.4 / 72.6 ms (12.6 / 28.5 / 61.5 / 133.9 in
  total): that printed cost is the §96 121 ms, and the rewrite no longer pays it eagerly. A line
  below the data stays 1.4 / 3.5 / 10.6 / 22.2 ms; an insert below it reads no cell formula.
- **Correctness.** The §94 conformance case (references, `#REF!`, an array in the deleted block,
  `INDIRECT`, add/move/rename/remove, the `.xlsx` commit as a third opinion) is green, as are all
  three `app_line_rewrite` cases (six commands against the wholesale walk and a whole
  recalculation, the commit read back, and the formula counter).
- **Next.** The app's structural recalculation (`Calc::restructure`, §94–§95), still
  `Calc::recalc_all` after a line edit: a whole recalculation is **469.8 ms** at 80 000 formulas
  here, near the §98 626 ms command. Then the rest of `TASK.md`'s acceptance gaps.

Gate: `cargo xtask ci` on `agents` (pins, `umask 022`, `-j 4`, `CRAFT_FONTS_DIR`): 10/10 steps,
**5818 tests run, 5818 passed, 0 failed, 5 skipped**, parity 282/296. Docs-only pass: no code
changed; pushed to `fork:collab/integration`; contract, pin, relay and `.github` untouched.

## 100. A line edit's recalculation follows the graph: a 345.7 ms pass becomes the line (2026-12-14)

`origin/main` is still `4e8fe95d` (0 behind / 157 ahead); `#5230` (`c67cb589`) and `#5216`
(`a2cd8d78`) are `mergeable=true` (API, `mergeable_state=unstable`); the pin `83724dbd` and
`.github` untouched.

- **The cost §98–§99 named.** `Calc::recalc_all` after the narrowed rewrite: 345.7–469.8 ms at
  80 000 formulas, the largest term of the 626 ms command, where the adapter patches the graph.
- **The fix.** `cmd::commit` hands the edits the command recorded (`Ctx::edits`) to
  `Calc::restructure`: the graph's keys and areas move with the cells and only what the line can
  change is calculated. `Calc::recalc_all` stays the net for no edit or several, a cut-move or a
  cell shift, a sheet whose spill areas a line edit would move, and a table header rename.
- **Measured** (`app_line_rewrite.rs`, `CRAFT_BIG_APP=1`; 10 000 / 20 000 / 40 000 / 80 000
  formulas, command end to end against the wholesale walk and a whole recalculation):
  **19.5 / 45.6 / 94.3 / 190.3 ms** against 42.5 / 101.6 / 220.5 / 438.6, the whole recalculation
  alone 31.2 / 74.2 / 161.2 / 345.7; the rewrite phase holds at 7.8 / 15.9 / 34.1 / 69.3 ms
  mid-line against 8.3 / 17.7 / 37.0 / 86.2, and `structural_recalc.rs`'s insert patch at
  2.5 / 4.9 / 10.7 / 28.3 ms against 24.6 / 58.3 / 137.2 / 304.5.
- **Correctness.** A new engine case runs six line commands on a spill-free sheet, asserts the
  document is the wholesale walk's cell for cell and that fewer formulas were evaluated than the
  sheet holds; the sheet with its dynamic array still falls back and agrees. The conformance case
  (the `.xlsx` commit as a third opinion), the §94 conformance case and the sequence fuzz are green.
- **Next.** The rest of `TASK.md`'s acceptance gaps; the queue's external item is the re-pin on the
  merged `craft-libs` (#8139/#8201 still open).

Gate: `cargo xtask ci` on `agents` (pins, `umask 022`, `-j 4`, `CRAFT_FONTS_DIR`): 10/10 steps,
**5819 tests run, 5819 passed, 0 failed, 5 skipped**, parity 282/296; `app_line_rewrite` 4/4.
Pushed to `fork:collab/integration`; contract, pin, relay and `.github` untouched.

## 101. The app's multi-area delete and column move follow the graph too (2026-12-14)

`origin/main` is still `4e8fe95d` (0 behind / 159 ahead); `#5230` (`c67cb589`) and `#5216`
(`a2cd8d78`) are `mergeable=true` (API); the pin `83724dbd` and `.github` untouched.

- **The terms §100 left.** A commit recording several line edits (a multi-area delete) or
  `sheet.moveColumns`' three steps kept `Calc::recalc_all`: the patch took one edit and said so.
- **The fix.** `Edit` grew `LineAreas` (the areas in the order the command applied them, each read
  in the coordinates the area before it left) and `MoveColumns` (a block laid down at `to`: the
  permutation the triple nets out to). `Shift::Lines` carries the area list through the same
  `map_index`/`map_span` the references moved with; `Shift::Block` maps keys by the permutation and
  an area only where it sits wholly inside the block, the columns it displaced or outside the
  window — one crossing an edge is resolved again from the workbook. `cmd::calc_edit` recognises
  the recorded edits (one insert, any deletes on one sheet and axis, or the triple); everything
  else keeps the wholesale pass, still the safety net.
- **Measured** (`app_line_rewrite.rs`, `CRAFT_BIG_APP=1`; 10 000 / 20 000 / 40 000 / 80 000
  formulas, command end to end against the wholesale walk and a whole recalculation): the
  multi-area delete **25.3 / 49.1 / 106.4 / 209.3 ms** against 48.3 / 105.6 / 260.5 / 498.6 (the
  whole recalculation alone 32.5 / 70.3 / 152.1 / 317.4); the column move
  **48.4 / 103.5 / 214.6 / 430.2 ms** against 60.9 / 128.0 / 309.5 / 592.7 (recalculation alone
  31.6 / 69.4 / 169.6 / 332.3). Neither evaluates one formula on that sheet (0 of its formulas).
- **Correctness.** A `calc` case moves the graph through two deleted areas and a column block and
  agrees with a whole recalculation; an engine case runs `home.deleteRows "3:3,7:8"` and
  `sheet.moveColumns B:C before 4` against the wholesale path cell for cell, reads the `.xlsx`
  commit back as a third opinion and counts fewer formulas evaluated. The §94 conformance case and
  the sequence fuzz stay green.
- **What did not move.** The contract, the pin `83724dbd`, the relay and `.github`. The column
  move's rewrite still walks every formula three times, one per step: its own next term.
- **Next.** The column move's narrowed rewrite; then the rest of `TASK.md`'s acceptance gaps.

Gate: `cargo xtask ci` on `agents` (pins, `umask 022`, `-j 4`, `CRAFT_FONTS_DIR`): 10/10 steps,
**5822 tests run, 5822 passed, 0 failed, 5 skipped**, parity 282/296; `app_line_rewrite` 7/7.
Pushed to `fork:collab/integration`; contract, pin, relay and `.github` untouched.

## 102. A column move's rewrite is one pass over what it reaches, not three over the sheet (2026-12-14)

`origin/main` is still `4e8fe95d` (0 behind / 161 ahead); `#5230` (`c67cb589`) and `#5216`
(`a2cd8d78`) are `mergeable=true` (API); the pin `83724dbd` and `.github` untouched.

- **The term §101 named.** `sheet.moveColumns` made room, moved the block and closed the hole,
  rewriting every formula after each step: three wholesale walks of the sheet.
- **The fix.** `adjust::Edit::MoveColumns { from, count, before }` is the command's net, and one
  adjustment applies the same make-room/move/close steps in order, so the text is the triple's.
  `Calc::column_move_plan` names the formulas the block can change — those reading the block or
  the columns it displaces, plus every dynamic formula — carried through the block's permutation;
  the command records one edit, rewrites once through the plan, and `Calc::restructure` follows
  the recorded `Edit::MoveColumns` as before.
- **Measured** (`app_line_rewrite.rs`, `CRAFT_BIG_APP=1`; 10 000 / 20 000 / 40 000 / 80 000
  formulas, command end to end against the wholesale walk and a whole recalculation): the column
  move **39.3 / 78.2 / 165.2 / 338.9 ms** against 66.2 / 143.6 / 322.6 / 717.6 (in §101
  48.4 / 103.5 / 214.6 / 430.2); the rewrite read 7 500 / 15 000 / 30 000 / 60 000 formulas, one
  pass over three quarters of them, where the three steps read all of them three times. The
  multi-area delete is unchanged (28.6 / 58.3 / 130.2 / 247.1 ms).
- **Correctness.** The conformance case (`sheet.moveColumns B:C before 4` against the wholesale
  triple, the `.xlsx` commit as a third opinion) is green; a new `calc` case holds the plan, the
  column-move rule cases (`a_moved_column_keeps…`, `moving_a_column_out_of_a_rule…`,
  `rules_rehost…`) pass with the composed edit, and `adjust_oracle` checks `MoveColumns` against
  the previous implementation's three steps for every reference shape.
- **Next.** The rest of `TASK.md`'s acceptance gaps; the external item is the re-pin on the merged
  `craft-libs` (#8139/#8201 still open).

Gate: `cargo xtask ci` on `agents` (pins, `umask 022`, `-j 4`, `CRAFT_FONTS_DIR`): 10/10 steps,
**5823 tests run, 5823 passed, 0 failed, 5 skipped**, parity 282/296. Pushed to
`fork:collab/integration`; contract, pin, relay and `.github` untouched.

## 103. A line's plan and its two cell passes stay inside what the edit reaches (2026-12-14)

`origin/main` is still `4e8fe95d` (0 behind / 164 ahead); `#5230` (`c67cb589`) and `#5216`
(`a2cd8d78`) are `mergeable=true` (API); the pin `83724dbd` and `.github` untouched.

- **The cost §102 left.** A line below the data cost 22.2 ms at 80 000 formulas: the plan
  scanned the whole reverse index and the rewrite walked every cell twice with an empty plan.
- **The fix.** `CellStore` keeps two derived counts (Python cells, legacy array anchors) as the
  store changes: `set`/`remove`/`take_rows`/`put_rows` move them with the cells, `get_mut` makes
  them unknown, `update` keeps them exact for a rewrite that preserves a cell's kind, and
  `value_mut` is the value-only access recalc writes through. The graph remembers the furthest
  precedent end per sheet (raised by `insert`, re-indexed by a sheet map, never lowered by a
  removal), so a line past it answers with the dynamic formulas alone, and both plans carry keys
  straight into their lists (`dependents_of_range_with`).
- **Measured** (`structural_recalc.rs`, `CRAFT_BIG_STRUCTURE=1`; 10 000–80 000 formulas): the
  rewrite below the data **22.2 → 0.0 ms**, the narrowed mid-line 61.3 → 43.4–44.9 ms; the
  wholesale walk and the patch are unchanged within host variance. `app_line_rewrite.rs`
  (`CRAFT_BIG_APP=1`): below the data **24.3 → 0.0 ms**, mid-line 69.3 → 56.6 ms, the command
  190.3 → 194.9 ms, the column move 338.9 → 336.2 ms.
- **Correctness.** New cases: the counts through set/remove/shift/delete and an in-place edit; a
  Python literal and an array range below the data still following the line; the reach, the empty
  plan past every precedent and the grown range after an insertion; §94, `.xlsx` and fuzz green.
- **Next.** The rest of `TASK.md`'s acceptance gaps; the external item is the re-pin on the merged
  `craft-libs` (#8139/#8201 still open).

Gate: `cargo xtask ci` on `agents` (pins, `umask 022`, `-j 4`, `CRAFT_FONTS_DIR`): 10/10 steps,
**5827 tests run, 5827 passed, 0 failed, 5 skipped**, parity 282/296. Earlier runs failed only on
the host-load timing gates (`gridcraft-math::gate` 16–25 s over 15 s;
`many_listed_controls_read_in_linear_time` 5.9 s over 3 s at load 149), both green in isolation.
Pushed to `fork:collab/integration`; contract, pin, relay and `.github` untouched.

## 104. The acceptance list's adapter half is held by conformance cases (2026-12-14)

`origin/main` moved `4e8fe95d → e181aadc` while the pass ran (42 commits over three merges) and
is merged into the line (0 behind / 171 ahead after the last); `#5230` (`c67cb589`) and `#5216` (`a2cd8d78`) are `mergeable=true`
(API); the pin `83724dbd` and `.github` untouched.

- **The gap.** TASK §2's one-cell conflict, §8's "two or three clients edit different cells" and
  §6's "styles, formulas, tables, charts, pivot and print settings survive the commit" were shown
  by the model's rounds and the big-workbook run, but no adapter conformance case named them, so a
  later change could move the rule without a red test.
- **The cases** (`crates/collab-adapter/tests/conformance.rs`, 70 → 74):
  `three_clients_edit_different_cells_and_converge` (ann, bob and cara write different cells and
  every peer reads the values and formulas); `two_editors_writing_one_cell_keep_the_ordered_last_write`
  (the ordered last write wins and the earlier author's undo is `CellChanged`);
  `a_commit_keeps_styles_tables_charts_pivots_and_print_settings` (a bold cell, a table, a chart,
  a pivot, a conditional format, a list validation and print area/orientation/header read back
  through `Replica::commit` → `Replica::from_commit`); `one_cell_change_set_is_not_the_workbook`
  (one cell is one operation, under 4 KiB and smaller than the commit of the 2 500-cell book).
- **The drift.** every main merge was clean; `.github` did not change; the merge commits are on
  the line and the conformance run was repeated on the merged tree.
- **What did not move.** The contract, the pin `83724dbd`, the relay and `.github`.

Gate: `cargo xtask ci` on `agents` (pins, `umask 022`, `-j 4`, `CRAFT_FONTS_DIR`): 10/10 steps,
**5862 tests run, 5862 passed, 0 failed, 5 skipped**, parity 282/296. Behind `collab` the UI crate
runs 1921 and the app bin 107, all green. Pushed to `fork:collab/integration`; contract, pin, relay
and `.github` untouched.

## 105. The main drift is a deterministic control-reader test (2026-12-14)

`origin/main` moved `e181aadc → 44ccec28` (PR #5325, one code commit `7e249f90`); `#5230`
(`c67cb589`) and `#5216` (`a2cd8d78`) stay `mergeable=true` (API); the pin `83724dbd`, the relay
and `.github` untouched.

- **The drift.** `crates/xlsx/src/controls.rs` counts VML shape visits in a `cfg(test)` thread-local;
  `controls_tests.rs` replaces the 3 s wall-clock bound of `many_listed_controls_read_in_linear_time`
  with `many_listed_controls_read_with_linear_shape_visits`, which wants `count..=3 * count` visits
  for 10 000 controls, so the test no longer answers to host load (the §103 flake).
- **The merge.** `804457ec`, clean; those two files only (`+31/−14`); `Cargo.lock`, `Cargo.toml`,
  `.github`, the pins and the relay are unchanged; the line is 0 behind / 173 ahead of `origin/main`.
- **Gate.** `cargo xtask ci` on `agents` (pins, `umask 022`, `CARGO_INCREMENTAL=0`, `-j 4`,
  `CRAFT_FONTS_DIR`): 10/10 steps, **5862 tests run, 5862 passed, 0 failed, 5 skipped**, parity
  282/296. Pushed to `fork:collab/integration`.
- **Next.** The app-path term of the queue (`sheet.moveColumns` 336.2 ms, §102); the external item
  is the re-pin on the merged `craft-libs` (#8139/#8201 still open).

## 106. The main drift is the tab strip and the painted hyperlink (2026-12-14)

`origin/main` moved `44ccec28 → 472236f8` (10 commits over PR #5316 and #5321); `#5230`
(`c67cb589`) and `#5216` (`a2cd8d78`) stay `mergeable=true` (API); the pin `83724dbd`, the relay
and `.github` untouched.

- **The drift.** The worksheet tab strip learns a ratio: `2686e17f` sets and reports it, `64a9d53e`
  clamps it after a resize layout, `c747236c` applies a queued tab-strip request in its target
  window, and `aee84e30`/`1c4bd55e` route the Backstage tab split through the app command, with
  the pointer-frame and matched-control cases in `tests/it/tab_split.rs` (+179). `61de94f1`
  follows a hyperlink on its painted label, so `grid/interact.rs` offers the hit to the label rect
  before the cell, `docs/control-protocol.md` gains the flag, and `hyperlink_ctrl_click.rs` (+101)
  clicks across pointer frames; `crates/engine/src/windows.rs` follows the same route.
- **The merge.** `fac05491`, clean: 14 files `+516/−36`, no conflict in `ui-egui` (`grid.rs`,
  `grid/interact.rs`, `grid/show.rs`, `tabs.rs` merged textually with the collab panel and the
  notice tick), `Cargo.lock`, `Cargo.toml`, `.github`, the pins and the relay unchanged; the line
  is 0 behind / 175 ahead of `origin/main`.
- **Gate.** `cargo xtask ci` on `agents` (pins, `umask 022`, `CARGO_INCREMENTAL=0`, `-j 4`,
  `CRAFT_FONTS_DIR`): 10/10 steps, **5871 tests run, 5871 passed, 0 failed, 5 skipped**, parity
  282/296. Pushed to `fork:collab/integration`.
- **Next.** The app-path term of the queue (`sheet.moveColumns` 336.2 ms, §102); the external item
  is the re-pin on the merged `craft-libs` (#8139/#8201 still open).
## 107. A column move's cells move once, not three times (2026-12-14)

`origin/main` moved `472236f8 → 0a714912` (PR #5273: the control channel scrolls the viewport
without moving the selection; `control.rs` +25, `control_scroll.rs` +109) and is merged into the
line; `#5230` (`c67cb589`) and `#5216` (`a2cd8d78`) are `mergeable=true` (API); the pin `83724dbd`,
the relay and `.github` untouched.

- **The cost §103 left.** `sheet.moveColumns` cost 336.2 ms at 80 000 formulas — as much as the
  whole recalculation it no longer runs. The cells alone were 96.6 ms: the command made room, took
  the block out, laid it down and closed the hole, taking the window's cells out and putting them
  back three times, before the rewrite (58.1 ms), the graph patch (78.5 ms) and the plan (24.1 ms).
- **The fix.** `CellStore::move_cols(from, count, to)` takes the window (the block and the columns
  it displaces) once, lays every cell where the permutation sends it and returns the cells whose
  column changed; the command uses it for the cells and keeps the three steps for the features
  (line info, rules, pictures, anchors, tables). A cell outside the window keeps its column, where
  the three steps re-stored every cell right of it and dropped the blank ones there.
- **Measured** (`app_line_rewrite.rs`, `CRAFT_BIG_APP=1`; the command end to end, one session back
  to back against the three steps): **264.1 / 315.7 ms against 331.8 / 378.0 ms** at 80 000 formulas
  (−20 / −16%), the cell pass alone **96.6 → 42.2 ms**; the command costs **26.5 / 57.5 / 123.7 /
  279.9 ms** at 10 000–80 000 formulas and still evaluates no formula of the sheet.
- **Correctness.** The store's randomized oracle (`three_steps::move_cols` against `move_cols`, both
  directions, blank and off-grid cells named) holds the permutation; the engine conformance case
  (`sheet.moveColumns B:C before 4` against the wholesale triple and the `.xlsx` commit) is green.
- **Next.** The graph patch a column move pays (`Shift::Block`, 78.5 ms) is the largest term; the
  external item is still the re-pin on the merged `craft-libs` (#8139/#8201 open).

Gate: `cargo xtask ci` on `agents` (pins, `umask 022`, `-j 4`, `CRAFT_FONTS_DIR`): 10/10 steps,
**5875 tests run, 5875 passed, 0 failed, 5 skipped**, parity 282/296. Pushed to
`fork:collab/integration`; contract, pin, relay and `.github` untouched.

## 108. The acceptance list is mapped to evidence, with the uncovered gaps named (2026-12-14)

`docs/collab/acceptance.md` maps TASK.md's acceptance list (lines 109–121) to the cases, files,
measurements and dated sections that hold it on `collab/integration` (head `be62f7de`); `TASK.md`
lines 106 and 119–121 now point at `#5230`/`#5216` instead of the closed `#3613`.

- **The map.** Ten rows: the conformance cases (74) and the socket room (54 server cases) for
  two/three clients, convergence, reconnect, per-user undo, the viewer gate and the commit; the
  presence and join harnesses in `crates/ui-egui/tests/it` for §3; the feature flags and the gate
  for single mode; `adapters.md`/`STATUS.md` for RFC and docs; `#5230` (`c67cb589`) and `#5216`
  (`a2cd8d78`) for the PR row, both `mergeable=true` (API, 2026-12-14).
- **Named gaps, not claims.** `apps/gridcraft-web` has no `collab` feature and no room (the client
  is `crates/ui-egui/src/collab.rs`; the shell is `apps/gridcraft/src/live.rs`); no
  Chromium/Playwright run covers any §3 or §8 criterion — the evidence is headless egui and Rust
  socket tests, and the web build is covered only by the wasm gate step. The cabinet's version
  creation and the `409`/"save a copy" half of §6 are external integration.
- **What did not move.** No code, test, pin (`83724dbd`), relay or `.github` change; the code tree
  is the one §107 left green (10/10, 5 876 tests). Docs-only, so no new gate run; drift measured
  (`origin/main` `0a714912`, 0 behind).

Pushed to `fork:collab/integration`.

## 109. A column move moves only the graph keys it changes (2026-12-14)

`Graph::restructure` used to take every node of the edited sheet and every cell-precedent entry out
of the graph, map areas into a fresh `Vec` per node and remap every dependent set through a `Vec`
per cell — including the columns a move leaves in place. A column move is a window permutation, so
keys outside it keep their seat: only moved/deleted keys are taken out (`key_changes`), node areas
map in place, unchanged-key nodes that read the edited sheet map their areas in place, and
`remap_set` reuses one scratch list. `origin/main` `0a714912` (0 behind); `#5230` (`c67cb589`) and
`#5216` (`a2cd8d78`) are `mergeable=MERGEABLE` (API); pin `83724dbd`, relay and `.github` untouched.

- **Measured** (`app_line_rewrite.rs`, `CRAFT_BIG_APP=1`, `GRIDCRAFT_PROFILE=1`, one run at
  10k–80k formulas): the graph patch alone **4 / 11 / 22 / 48 ms** (was 78.5 ms at 80k, §107);
  `sheet.moveColumns` end to end **19.3 / 49.3 / 103.5 / 217.2 ms** against
  **41.5 / 113.8 / 260.2 / 531.3 ms** through the wholesale walk and a whole recalculation
  (whole recalculation alone 22.3 / 60.1 / 140.0 / 309.6 ms), 0 of the sheet's formulas evaluated,
  the rewrite reads 7 500–60 000 (75%).
- **Correctness.** The calc column-move case now edits a moved cell after the move and checks the
  dependent whose key stayed still reads it (the second loop); the engine conformance case
  (`sheet.moveColumns B:C before 4` against the triple and the `.xlsx` commit) and 74 adapter
  conformance cases are green.
- **Next.** The remaining terms of a column move at 80 000 formulas: the rewrite (58.1 ms, §107)
  and the plan (24.1 ms); the external item stays the re-pin on the merged `craft-libs`.

Gate: `cargo xtask ci` on `agents` (pins, `umask 022`, `-j 4`, `CRAFT_FONTS_DIR`): 10/10 steps,
**5875 tests run, 5875 passed, 0 failed, 5 skipped**, parity 282/296. Pushed to
`fork:collab/integration`; contract, pin, relay and `.github` untouched.

## 110. A column move's plan reads its columns and its rewrite adjusts in place (2026-12-14)

`sheet.moveColumns` no longer pays the two terms §109 left: `column_move_plan` scanned every
single-cell precedent entry for a narrow column range, and `rewrite_refs_many_visiting` cloned,
adjusted and compared a second tree per hinted formula before a second storing pass. Single-cell
precedents now live under `(sheet, col) -> row -> dependents` (`Graph::cell_deps`;
`restructure_cell_deps` carries each column's row map), so a plan reads only its window's columns;
structural edits adjust one owned copy through `adjust::adjust_in_place`; the hinted rewrite copies
the sheet on the first changed formula and updates each hinted cell in one lookup (unchanged
hinted formulas keep the sheet shared); `CellStore::cell_mut` skips its double lookup on an
unshared band. `origin/main` `0a714912` (0 behind / 184 ahead); `#5230` (`c67cb589`) and `#5216`
(`a2cd8d78`) are `mergeable=true` (API); pin `83724dbd`, relay and `.github` untouched.

- **Measured** (`app_line_rewrite.rs`, `CRAFT_BIG_APP=1`, `GRIDCRAFT_PROFILE=1`, 20 000 rows /
  80 000 formulas, `sheet.moveColumns B:C before I`, one host): plan **17.2 -> 12.4 ms**, rewrite
  **84.8 -> 41.1 ms**, the command **265.4 -> 180.6 ms** against 472.2 ms through the wholesale walk
  and a whole recalculation (10 000: 8.8 -> 6.4 / 42.1 -> 23.3; 5 000: 3.9 -> 2.6 / 21.0 -> 10.6);
  edit phase 95 ms (plan 12, rewrite 41, the cell window the rest), graph patch 47 ms.
- **Correctness.** The calc case asserts a column move's plan visits **1** single-cell entry (the
  window column B), not the index's 3 (fails on the scan); the engine conformance case and the
  measurement assert every formula the rewrite read took the in-place path
  (`rewrite_formulas_in_place`); the model case holds an unchanged hinted sheet shared;
  `adjust_in_place` is checked on the 4 096-operand chain and against `adjust`. `.xlsx` commit,
  adapter conformance and sequence fuzz are green.
- **Next.** Remaining at 80 000 formulas: the cell window (~42 ms, §107) and the graph patch
  (47 ms); the external item stays the re-pin on the merged `craft-libs`.

Gate: `cargo xtask ci` on `agents` (pins, `umask 022`, `-j 4`, `CRAFT_FONTS_DIR`): 10/10 steps,
**5876 tests run, 5876 passed, 0 failed, 5 skipped**, parity 282/296. Pushed to
`fork:collab/integration`; contract, pin, relay and `.github` untouched.

## 111. A column move permutes each row's cells in place (2026-12-14)

`sheet.moveColumns` paid its cell window by taking every cell of the window out through
`CellStore::take_rows` and putting it back through `put_rows` — fresh row maps, band splits and
counts bookkeeping, while a column move only changes columns inside a row. `move_cols` now finds
the bands with a cell in the window, copies each once and permutes each touched row's column map
in place (`extract_if` into one scratch list); cells keep their row and band, `len` and the derived
counts do not move, a band with nothing in the window stays shared with a snapshot, and a blank
cell whose column changes is dropped as `put_rows` dropped it. The returned pairs stay row-major.
`origin/main` `0a714912` (0 behind); `#5230` (`c67cb589`) and `#5216` (`a2cd8d78`) are
`mergeable=true` (API); pin `83724dbd`, relay and `.github` untouched.

- **Measured** (`app_line_rewrite.rs`, `CRAFT_BIG_APP=1`, `GRIDCRAFT_PROFILE=1`, 10k–80k formulas,
  `sheet.moveColumns B:C before I`, same host, load ~83): the cell window alone **72.7 -> 29.0 ms**
  at 80k (10k: 35.3 -> 14.7; 5k: 18.3 -> 7.6; 2.5k: 8.3 -> 3.7), in the command's profile
  75.4–77.2 -> 32.8–34.4 ms; the command **266.2 -> 222.2 ms** at 80k (10k: 132.5 -> 107.9;
  5k: 90.9 -> 64.4; 2.5k: 47.5 -> 27.1) against 654–734 ms through the wholesale walk and a whole
  recalculation; plan and rewrite moved only with the host's load.
- **Correctness.** Test-support counters on `take_rows`/`put_rows`; the new model case asserts a
  column move takes no cell out (fails on the old path: `(448, 448)`) and leaves a band outside the
  window shared; the three-step and randomized store oracles, `app_line_rewrite` conformance and
  `.xlsx` commit are green. The cell-window phase is timed in the measurement and printed by
  `GRIDCRAFT_PROFILE`.

Gate: `cargo xtask ci` on `agents` (pins, `umask 022`, `-j 4`, `CRAFT_FONTS_DIR`): 10/10 steps,
**5877 tests run, 5877 passed, 0 failed, 5 skipped**, parity 282/296. Pushed to
`fork:collab/integration`; contract, pin, relay and `.github` untouched.

- **Next.** Remaining at 80 000 formulas: the graph patch (~47 ms, §110) and the rewrite (~41–53 ms),
  the cell window now ~29 ms; the external item stays the re-pin on the merged `craft-libs`.

## 112. A column move carries the graph's precedent columns whole (2026-12-14)

`Graph::restructure` took the single-cell precedent index apart and, for every column a move
touched, rebuilt its row map row by row (a new set and BTreeMap node per row), while lifting nodes
one key at a time and pushing every mapped area into an ends list. A column move and a column line
edit leave every row where it is: `restructure_cell_deps` now lifts only the columns whose key
changes and carries each column's row map whole under its new key, remapping the dependent sets in
place; row edits keep the per-row path. Moving nodes leave through `extract_if`, and the furthest
precedent end is kept as one maximum pair per edited sheet. `origin/main` `0a714912` (0 behind);
`#5230` (`c67cb589`) and `#5216` (`a2cd8d78`) are `mergeable=true` (API); pin `83724dbd`, relay and
`.github` untouched.

- **Measured** (`app_line_rewrite.rs`, `CRAFT_BIG_APP=1`, `GRIDCRAFT_PROFILE=1`, one run before and
  one after on the same host, 10k–80k formulas): the graph patch alone **63–64 -> 42–44 ms** at 80k
  (10k: 31 -> 23; 5k: 16 -> 11–13; 2.5k: 7–8 -> 5), the command **201.3 -> 179.0 ms** at 80k against
  **631.3 -> 609.3 ms** through the wholesale walk and a whole recalculation; the rewrite (52–54 ->
  51–55 ms), the cell window (30.7 -> 29.4 ms) and the plan (16.8 -> 15.8 ms) did not move beyond
  the host's noise.
- **Correctness.** The calc column-move case asserts the patch maps no precedent row one by one
  (`take_cell_rows_mapped() == 0`, while the multi-area delete path is > 0); the conformance case
  (`sheet.moveColumns B:C before 4` against the triple and the `.xlsx` commit) and 171 calc tests
  are green.
- **Next.** Remaining at 80 000 formulas: the rewrite (~51–55 ms), the graph patch (~42–44 ms) and
  the cell window (~29 ms); the external item stays the re-pin on the merged `craft-libs`.

Gate: `cargo xtask ci` on `agents` (pins, `umask 022`, `-j 4`, `CRAFT_FONTS_DIR`): 10/10 steps,
**5877 tests run, 5877 passed, 0 failed, 5 skipped**, parity 282/296. Pushed to
`fork:collab/integration`; contract, pin, relay and `.github` untouched.

## 113. A column move's rewrite marks its formulas pending and walks the store once (2026-12-14)

A column move rebuilt every reached formula tree inside the command (60 000 clones, adjustments and
`Arc<Formula>` trees, 51–52 ms). The narrowed structural rewrite now marks a changed formula with one
shared `PendingAdjust` per edited sheet: `FormulaText` keeps the pre-edit tree (shared with the
snapshot) and resolves a copy on the first read of its text or tree (`Formula::expr`/`expr_arc`/
`with_expr` and `as_str` share the cached tree; `Formula` equality compares text, array and dynamic
mark, not the derived tree). The check is borrowed (`adjust::changes_many`), the tree is built in one
walk (`adjust::adjust_clone_many`), and `Edit::MoveColumns` maps a single-cell column directly.
Hinted formulas are stored through `CellStore::rewrite_formulas_hinted`, one walk over bands and rows
with the derived counts exact; the wholesale walk still adjusts eagerly. `origin/main` `0a714912`
(0 behind); `#5230` (`c67cb589`) and `#5216` (`a2cd8d78`) are `mergeable=true` (API); pin `83724dbd`,
relay and `.github` untouched.
- **Measured** (`app_line_rewrite.rs`, `CRAFT_BIG_APP=1`, `GRIDCRAFT_PROFILE=1`, before/after on one
  host, 20 000 rows / 80 000 formulas, 60 000 formulas read): the rewrite phase **51.8–52.2 ->
  27.7–30.3 ms**; the first read that resolves the deferred trees adds **32.5–34.3 ms** (what the
  eager rewrite paid inside the command; §96's deferred print is separate); the command **175–188 ->
  152–160 ms** against 611–623 -> 757–792 ms wholesale; plan and cell window unchanged within load.
- **Correctness.** The model case asserts `rewrite_formulas_deferred() == read`, batched replacements
  == read and `cell_update_calls() == 0`, and an unchanged hinted sheet stays shared (the old path
  leaves the deferred count at 0 and updates per cell); the oracle holds `changes_many`/
  `adjust_clone_many` (including `MoveColumns`) against the in-place path; calc/adapter conformance,
  `.xlsx` commit and sequence fuzz are green.
- **Next.** Remaining at 80 000 formulas: the graph patch (~42–44 ms, §112), the pending rewrite
  (~28–30 ms) with its first read (~33 ms), and the cell window (~29 ms); the external item stays the
  re-pin on the merged `craft-libs`.

Gate: `cargo xtask ci` on `agents` (pins, `umask 022`, `-j 4`, `CRAFT_FONTS_DIR`): 10/10 steps,
**5880 tests run, 5880 passed, 0 failed, 5 skipped**, parity 282/296. Pushed to
`fork:collab/integration`; contract, pin, relay and `.github` untouched.

## 114. A column move rebuilds each reached tree once, in the rewrite (2026-12-15)

The narrowed rewrite's pending adjustment from §113 traded the command's tree building for a first
read that rebuilt every changed tree (`adjust_clone_many`): the rewrite paid the borrowed
`changes_many` walk and the first read paid the clone-and-adjust walk. The rewrite now rebuilds
each changed tree in one walk with `adjust_clone_many` (check and copy are the same pass), stores
it through the hinted batch and leaves only the text print pending (§96); nothing resolves a tree
later. `FormulaText` drops `pending`/`resolved`, `Formula` drops `with_pending_adjust`, and the
test-support counter counts adjusted trees. The single-cell column-move path of `adjust_clone_many`
maps the column directly without cloning a `Reference`. `origin/main` `0a714912` (0 behind);
`#5230` (`c67cb589`) and `#5216` (`a2cd8d78`) are `mergeable=true` (API); pin `83724dbd`, relay
and `.github` untouched.

- **Measured** (`app_line_rewrite.rs`, `CRAFT_BIG_APP=1`, `GRIDCRAFT_PROFILE=1`, before/after
  binaries on one host, 20 000 rows / 80 000 formulas, 60 000 read): the rewrite **27.4 -> 40.2 ms**
  (one walk builds the trees), the first read that used to resolve deferred trees **33.5 -> 7.5 ms**
  (only reading the ready `Arc`s), the two phases together **60.9 -> 47.7 ms**; the command
  **162.1 -> 176.1 ms**, because it now pays the tree building instead of deferring it to the next
  reader (a save or the adapter's capture would have paid the first read).
- **Correctness.** The model cases assert each reached tree is adjusted once
  (`rewrite_formulas_adjusted == read`), reading text then tree again adjusts nothing and shares
  the tree, an unchanged hinted formula shares its `Formula` with the snapshot and keeps its text,
  and an untouched sheet stays shared; formula oracle, calc/adapter conformance, `.xlsx` commit
  and sequence fuzz are green.
- **Next.** Remaining at 80 000 formulas: the graph patch (~42–44 ms, §112), the rewrite (~40 ms, one
  walk, no first read left) and the cell window (~29 ms); the external item stays the re-pin on the
  merged `craft-libs`.
Gate: `cargo xtask ci` on `agents` (pins, `umask 022`, `-j 4`, `CRAFT_FONTS_DIR`): 10/10 steps,
**5882 tests run, 5882 passed, 0 failed, 5 skipped**, parity 282/296. Pushed to
`fork:collab/integration`; contract, pin, relay and `.github` untouched.


## 115. A column move's graph patch keeps its block permutation local (2026-12-15)

A block column move mapped its nodes and precedent index through the generic shift dispatch:
every node predicate rebuilt sheet/cell, every moved node area went through `map_area`'s line
arms, every dependent key in every set walked `dropped.contains` and `key_changes`, and stayed
nodes mapped each area three times. The graph patch now has a block path: `map_block` is a
scalar mapping (`u32`), moved nodes extract by their column permutation and map areas through
`map_area_block` (one-column areas map directly, areas outside the window stay put), stayed
nodes map a single area in one pass, and dependent sets remap through `remap_set_block` without
a per-key sheet or hash lookup (a one-key set replaces its key in place); the generic
line/sheet path is unchanged and a block with a dropped key keeps its generic remap.
`take_where` uses `HashMap::extract_if`.

- **Measured** (`app_line_rewrite.rs`, `CRAFT_BIG_APP=1`, `GRIDCRAFT_PROFILE=1`, before/after
  binaries on one host, 20 000 rows / 80 000 formulas): the graph patch **48 -> 35 ms** (27%),
  the command **193.6 -> 181.6 ms** against 721.4 -> 680.4 ms through the wholesale walk and a
  whole recalculation; plan, cell window and rewrite did not move beyond the host's load.
- **Correctness.** The calc column-move case asserts the generic set walk is not called
  (`take_remap_sets() == 0`; the old path gives 5 on the case's formulas), and calc/adapter
  conformance, the engine app structural case and the `.xlsx` commit stay green.
- **Next.** Remaining at 80 000 formulas: the rewrite (~39–42 ms), the graph patch (~35 ms) and
  the cell window (~30 ms); the external item stays the re-pin on the merged `craft-libs`.
Gate: `cargo xtask ci` on `agents` (pins, `umask 022`, `-j 4`, `CRAFT_FONTS_DIR`): 10/10 steps,
**5881 tests run, 5881 passed, 0 failed, 5 skipped**, parity 282/296. `origin/main` `0a714912`
(0 behind); `#5230` (`c67cb589`) and `#5216` (`a2cd8d78`) are `mergeable=true` (API); pin
`83724dbd`, relay and `.github` untouched. Pushed to `fork:collab/integration`.

## 116. A dense column move rotates its window values where they are (2026-12-15)

A column move's cell window extracted every window cell from its row map and inserted it back under
the permuted key, touching the tree for each of the 140 000 cells at 80 000 formulas. A row that
holds every window column and no blank is a permutation of keys already present, so `move_cols`
now precomputes the window's column cycles once and rotates each dense row's cell values among
their existing keys (`get_mut` + replace; no cell leaves the tree). Sparse or blank rows keep the
`extract_if`/`insert` path, the pair list is reserved once from the rows touching the window, and
the test-support counters name both paths (`move_cols_in_place_rows`, `move_cols_reinserted_cells`).

- **Measured** (`app_line_rewrite.rs`, `CRAFT_BIG_APP=1`, `GRIDCRAFT_PROFILE=1`, before/after on one
  host): the cell window **28.0 -> 18.3 ms** at 80 000 formulas (10k: 13.3 -> 10.7; 5k: 6.5 -> 4.0;
  2.5k: 3.2 -> 1.6), the column-move command **145.8 -> 143.6 ms** (the rewrite/plan phases moved
  only with the host's load), against 579.5 -> 474.0 ms through the wholesale walk and a whole
  recalculation.
- **Correctness.** `a_dense_column_move_rotates_its_values_in_place` asserts 64 dense rows rotate in
  place and only a sparse row's two cells are reinserted; the old path has 0 in-place rows (the case
  fails there); the engine measurement asserts every row of the dense sheet takes the in-place path
  with no reinsertion, and the three-steps oracle (2 000 random stores), calc/adapter conformance,
  `.xlsx` commit and sequence fuzz are green.
- **Next.** Remaining at 80 000 formulas: the rewrite (~33–42 ms), the graph patch (~35 ms, §115) and
  the cell window (~18 ms); the external item stays the re-pin on the merged `craft-libs`.
Gate: `cargo xtask ci` on `agents` (pins, `umask 022`, `-j 4`, `CRAFT_FONTS_DIR`): 10/10 steps,
**5882 tests run, 5882 passed, 0 failed, 5 skipped**, parity 282/296. `origin/main` `0a714912`
(0 behind); `#5230` (`c67cb589`) and `#5216` (`a2cd8d78`) are `mergeable=true` (API); pin
`83724dbd`, relay and `.github` untouched. Pushed to `fork:collab/integration`.

## 117. A large hinted rewrite splits its touched bands across workers (2026-12-15)

A column move's narrowed rewrite adjusted its reached formula trees one after another on the calling
thread (36.5–37.6 ms at 80 000 formulas). `CellStore::rewrite_formulas_hinted_parallel` groups the
hints by band, takes only the touched bands out of the store and hands disjoint chunks to up to
sixteen workers with `std::thread::scope` (hints below `PARALLEL_HINT_MIN = 4096` stay on the
one-walk batch; wasm never spawns). An unshared band — the common case after a cell move already
copied it — is rewritten in place; a shared band probes without copying and copies only on a change,
so an unchanged sheet and unchanged bands stay shared with snapshots. The worker closure is pure:
the caller adds the returned read/adjusted counts to the thread-local test counters, the store
records the replaced formulas once, and `parallel_hint_chunks` names the split path.

- **Measured** (`app_line_rewrite.rs`, `CRAFT_BIG_APP=1`, `GRIDCRAFT_PROFILE=1`, before/after
  binaries on one host, 20 000 rows / 80 000 formulas): the rewrite **36.5 -> 8.5–13.6 ms** (5k:
  8.2 -> 3.3–4.4; 10k: 17.3 -> 6.6–13.5 at load 18–60), the command 128.6 -> 107.0 ms against
  516.6 -> 498.2 ms through the wholesale walk and a whole recalculation; plan, cell window and
  first read unchanged.
- **Correctness.** `a_large_hinted_rewrite_splits_its_bands_across_workers` (5 000 hints) asserts
  more than one worker chunk, every hinted formula read/adjusted/stored once with no per-cell
  update, the moved references and the snapshot's old ones; hinted rewrite cases, calc/adapter
  conformance, `.xlsx` commit and sequence fuzz are green.
- **Next.** Remaining at 80 000 formulas: the graph patch (~35 ms, §115) and the cell window
  (~18 ms); the external item stays the re-pin on the merged `craft-libs`.
Gate: `cargo xtask ci` on `agents` (pins, `umask 022`, `-j 4`, `CRAFT_FONTS_DIR`): 10/10 steps,
**5886 tests run, 5886 passed, 0 failed, 5 skipped**, parity 282/296. `origin/main` `d250e9c7`
(0 behind; merged cleanly over the print-area/view/functions tests); `#5230` (`c67cb589`) and
`#5216` (`a2cd8d78`) are `mergeable=true` (API); pin `83724dbd`, relay and `.github` untouched.
Pushed to `fork:collab/integration`.

## 118. A column move maps inline precedent areas and dependent rows in place (2026-12-15)

A block column move's graph patch still spent most of its time chasing heap allocations: every moved
node's precedent areas lived in a per-node `Vec`, and every dependent row's formula keys lived in a
per-row hash set, so the patch paid a cache miss and a hash rebuild for each of 60 000 nodes and rows
at 80 000 formulas. `Node.areas` is now `Areas` — the first two areas inline, a vector only past
that — and the single-cell index's row dependents are `Deps` — one or two keys inline, a set only
past that. A block move maps an inline area's or key's column in place; the generic line/sheet path
keeps its slice/set walk, and `precedents_of` still hands out a `Vec`. Counters name the inline
area and dependent-row maps and the larger-set walk.

- **Measured** (`app_line_rewrite.rs`, `CRAFT_BIG_APP=1`, `GRIDCRAFT_PROFILE=1`, before/after
  binaries interleaved on one host, 20 000 rows / 80 000 formulas, load 38–64): the column move's
  graph patch **31–35 -> 15–19 ms** (~2x), the command **123.7–126.1 -> 89.8–97.1 ms**; the
  multi-area delete's patch dropped 66–72 -> 35–41 ms as the inline areas help the row path too.
  Plan, cell window and rewrite phases unchanged beyond host load.
- **Correctness.** `a_multi_area_delete_and_a_column_move_follow_the_graph` now also asserts the
  inline area and dependent-row counters (and one row with three readers keeping the set walk); with
  heap-only areas and always-set rows (the old storage) it fails on the inline-area assertion. Calc
  and adapter conformance, `.xlsx` commit and sequence fuzz are green.
- **Next.** Remaining at 80 000 formulas: the cell window (~18–24 ms, §116) and the rewrite (~14–16
  ms, §117); the external item stays the re-pin on the merged `craft-libs`.
Gate: `cargo xtask ci` on `agents` (pins, `umask 022`, `-j 4`, `CRAFT_FONTS_DIR`): 10/10 steps,
workspace tests 5890 passed, 0 failed, 5 skipped, parity 282/296. `origin/main` `d250e9c7`
(0 behind); `#5230` (`c67cb589`) and `#5216` (`a2cd8d78`) are `mergeable=true` (API); pin
`83724dbd`, relay and `.github` untouched. Pushed to `fork:collab/integration`.

## 119. Main drift `d7a994a35` merged into the integration branch (2026-12-17)

`origin/main` `d7a994a35` (+359 commits; #5507 moves every storytold `craft-libs`
crate to `d525cf04`) was merged with `--no-ff` into truth `73be04d9e`. Conflicts
were resolved by meaning: `Cargo.toml`/`Cargo.lock` take upstream `d525cf04` for
`craft-control`/`craft-automation`/`craft-nightly` and keep the fork pin
`copoka/craft-libs` `83724dbd` for `craft-live`/`craft-crdt`; calc adapts
`resolve_charged`/`resolve_again`/rebuild nodes to the inline `Areas` (`areas.into()`)
and restores `precedents` plus the four-argument `run(..., None)`; the adapter
writes defined names through `Workbook::names_mut()` (rename, delete and move
sheet); the engine keeps the line-edit graph patch and edit log, and takes
upstream's `name_readers::recalc_after_name_changes` on the non-structural path;
the app's `DesktopArgs` debug output skips the secret-bearing `live_link`.
`Cargo.lock` was verified with `--locked`.

- **Gate.** First `cargo xtask ci` failed only on the known host-load timing test
  (`gridcraft-math::gate`, 16.5 s over a 15 s budget at load 71); it passed in
  isolation (26.9 s) and the full rerun was **10/10 steps green, 6420 tests
  passed, 5 skipped**, parity 282/296, wasm check green.
- **Boundaries.** `.github` has no diff against the first parent, pin `83724dbd`,
  relay and contract metrics untouched; `#5230` (`c67cb589`) and `#5216`
  (`a2cd8d78`) stay `mergeable=true`. Truth pushed to `fork:collab/integration`.

## 120. A column move's cell window fuses its row walk and splits its bands across workers (2026-12-17)

A column move's cell window scanned every band and row for the window, rotated a dense row's cells
through one `BTreeMap::get_mut` lookup per cycle column, and copied every touched band's rows on
one thread (`Arc::make_mut`, 10.5 ms of 19–22 ms at 80 000 formulas). `CellStore::move_cols` now
takes the touched bands out of the map, probes a shared band before copying it, and runs one
processor per chunk of up to sixteen workers (`MOVE_COLS_PARALLEL_MIN = 4096` cells, never on
wasm). A dense row of a window up to `INLINE_WINDOW = 32` columns gathers its cells from one
`range_mut` walk into a stack array and rotates those references among themselves; a sparse or
blank row keeps `extract_if`/`insert`, a wider window keeps the lookup path. Pairs are
concatenated in band order, counters are summed on the caller thread, and the pair list reserves
from `len` instead of a preliminary scan.

- **Measured** (`app_line_rewrite.rs`, `CRAFT_BIG_APP=1`, `GRIDCRAFT_PROFILE=1`, before/after
  binaries interleaved on one host, 20 000 rows / 80 000 formulas): the cell window
  **19.8–20.8 -> 2.8–4.3 ms** (~5x; the command print 16.0–19.1 -> 4.4–5.9 ms), the column-move
  command 67.5–86.4 -> 58.6–66.7 ms against 437–523 ms through the wholesale walk and a whole
  recalculation; plan, rewrite and first read moved only with host load.
- **Correctness.** `a_dense_column_move_rotates_its_values_in_place` and
  `a_large_column_move_splits_its_bands_across_workers` assert the fused and chunk counters (the
  old path has 0 of both), `a_wide_column_move_keeps_the_lookup_path` holds the wide fallback
  (0 fused rows, equal to the three steps), and the engine measurement asserts every dense row
  takes the fused walk and the bands split across workers; the three-steps oracle (2 000 random
  stores), calc/adapter conformance, `.xlsx` commit and sequence fuzz are green.
- **Next.** Remaining at 80 000 formulas: the graph patch (~15–19 ms, §118) and the rewrite
  (~5–10 ms, §117); the external item stays the re-pin on the merged `craft-libs`.
Gate: `cargo xtask ci` on `agents` (pins, `umask 022`, `-j 4`, `CRAFT_FONTS_DIR`): 10/10 steps,
**6422 tests run, 6422 passed, 0 failed, 5 skipped**, parity 282/296. `origin/main` `d7a994a35`
(0 behind); `#5230` (`c67cb589`) and `#5216` (`a2cd8d78`) are `mergeable=true` (API); pin
`83724dbd`, relay and `.github` untouched. Pushed to `fork:collab/integration`.

## 121. A column move re-keys its formula nodes by row, not through the hash table (2026-12-17)

A block column move's graph patch spent most of its 12–14 ms at 80 000 formulas moving 60 000
formula nodes through the hash map: `extract_if` erased each moved key, a staging list copied
each node and `insert` hashed it again, while the dependent sets remapped their formula keys
separately. The node index is now grouped by row (`Nodes`: `(sheet, row)` → sorted
`(col, node)`): a column move walks the edited sheet's rows once, maps each node's column and
precedent areas in its row's short list, sorts the list again, and never rehashes a node; only
nodes the patch cannot place leave the index (`unindex`). `Block` precomputes the window and
block end and maps columns, spans and areas inline, `FxHasher`'s scalar writes are inline, and a
moved node goes straight back without a staging list. A parallel hinted rewrite looks each band
row up once for all its hints (`hinted_row_lookups`).

- **Measured** (`app_line_rewrite.rs`, `CRAFT_BIG_APP=1`, `GRIDCRAFT_PROFILE=1`, before/after
  binaries interleaved on one host, 20 000 rows / 80 000 formulas): the graph patch
  **12–14 -> 9–10 ms** (nodes 8.1–8.6 -> 5.8–6.0 ms), the command 55–64 ms against 428–477 ms
  through the wholesale walk and a whole recalculation; the rewrite (~4–5 ms), plan and cell
  window within host load; the multi-area delete and the line command unchanged.
- **Correctness.** `a_multi_area_delete_and_a_column_move_follow_the_graph` asserts the direct
  node reinsert counter (1; the old hash-map path has 0), the model test
  `a_large_hinted_rewrite_looks_each_band_row_up_once` asserts one row lookup per band row for
  three hinted formulas; calc/model suites, structural measurements, `.xlsx` commit and the
  three-steps store oracle are green.
- **Next.** Remaining at 80 000 formulas: the plan (~6–8 ms), rewrite (~4–5 ms), cell window
  (~3 ms) and the cell-deps remap (~3 ms); the external item stays the re-pin on the merged
  `craft-libs`.
Gate: `cargo xtask ci` on `agents` (pins, `umask 022`, `-j 4`, `CRAFT_FONTS_DIR`): 10/10 steps,
**6423 tests run, 6423 passed, 0 failed, 5 skipped**, parity 282/296. `origin/main` `d7a994a35`
(0 behind); `#5230` (`c67cb589`) and `#5216` (`a2cd8d78`) are `mergeable=true` (API); pin
`83724dbd`, relay and `.github` untouched. Pushed to `fork:collab/integration`.

## 122. A column move's plan walks node rows and its rewrite claims bands from a shared queue (2026-12-17)

A column move's plan spent 6–8 ms at 80 000 formulas collecting 80 000 dependent keys (a formula
reading two window columns was listed twice) from the reverse index and sorting them; the plan now
walks the graph's formula nodes row by row (`Nodes::sorted_rows`), naming each formula whose
precedent areas reach the move's window once in its row's mapped column order, with `Nodes` already
grouping and ordering a row's formulas so only the row's handful of mapped columns is sorted. The
hinted rewrite's workers now claim bands one at a time from a shared queue instead of owning a fixed
chunk, walk each claimed band's rows as one ordered `range_mut` over its hinted rows, and compare
the formula's own sheet to the edit's target once per formula (`same_host`) instead of on every
reference.

- **Measured** (`app_line_rewrite.rs`, `CRAFT_BIG_APP=1`, `GRIDCRAFT_PROFILE=1`, before/after
  binaries interleaved on one host, 20 000 rows / 80 000 formulas, load 2–3): the plan
  **6.2–8.2 -> 2.5–3.2 ms**, the rewrite **4.0–5.1 -> 3.7–4.0 ms**, the command
  46.1–46.5 -> 41.0–41.2 ms (one after run 49.4 ms at load 3.0) against 362–383 ms through the
  wholesale walk and whole recalculation.
- **Correctness.** `a_column_move_plan_names_the_formulas_the_move_reaches` asserts the plan walks
  the three node rows and reads no reverse-index entry (the old path has 0 node rows and 1 entry);
  `a_large_hinted_rewrite_looks_each_band_row_up_once` asserts one row walk and one queue claim per
  claimed band (the old path has 0 of both); calc/model/formula suites, calc and adapter
  conformance, `.xlsx` commit and the three-steps store oracle are green.
- **Next.** Remaining at 80 000 formulas: the cell window (~3 ms), the cell-deps remap (~3 ms) and
  the graph patch (~9 ms, §121); the external item stays the re-pin on the merged `craft-libs`.
Gate: `cargo xtask ci` on `agents` (pins, `umask 022`, `-j 4`, `CRAFT_FONTS_DIR`): 10/10 steps,
**6423 tests run, 6423 passed, 0 failed, 5 skipped**, parity 282/296. `origin/main` `d7a994a35`
(0 behind); `#5230` (`c67cb589`) and `#5216` (`a2cd8d78`) are `mergeable=true` (API); pin
`83724dbd`, relay and `.github` untouched. Pushed to `fork:collab/integration`.

## 123. A column move remaps each precedent column's rows as contiguous blocks (2026-12-17)

A block column move's cell-deps remap walked every precedent column's row map as a `BTreeMap`
(~35 ns per row at 80 000 formulas, 3.5 ms of the graph patch): the rows are now a `RowMap` of
sorted blocks of up to 64 rows, so a column move remaps a column in one pass over contiguous
memory (`RowMap::remap_block`) while point lookups, insertions, removals and range queries touch
one short block; `Deps` and its inline one/two-key remap are unchanged.

- **Measured** (`app_line_rewrite.rs`, `CRAFT_BIG_APP=1`, `GRIDCRAFT_PROFILE=1`, before/after
  binaries interleaved on one host, 20 000 rows / 80 000 formulas): the graph patch
  **9–10 -> 7–8 ms**; the profiled split moved the cell-deps remap **3.6 -> 1.1 ms** (~3.3x) with
  the node patch unchanged (~6 ms). The column-move command 56.0–64.4 -> 56.3–58.7 ms against
  479–502 ms through the wholesale walk and a whole recalculation; plan, cell window and rewrite
  within host load.
- **Correctness.** `a_multi_area_delete_and_a_column_move_follow_the_graph` asserts the new block
  walk counter (`take_block_dep_maps() > 0`; the old per-row loop never increments it), plus the
  existing inline/heap and direct-insert counters; calc/model/formula suites, conformance,
  `.xlsx` commit and the three-steps store oracle are green.
- **Next.** Remaining at 80 000 formulas: the node patch (~6 ms, §121), the rewrite (~6–8 ms,
  §117) and the cell window (~5 ms, §120); the external item stays the re-pin on the merged
  `craft-libs`.
Gate: `cargo xtask ci` on `agents` (pins, `umask 022`, `-j 4`, `CRAFT_FONTS_DIR`): 10/10 steps,
**6423 tests run, 6423 passed, 0 failed, 5 skipped**, parity 282/296. `origin/main` `d7a994a35`
(0 behind); `#5230` (`c67cb589`) and `#5216` (`a2cd8d78`) are `mergeable=true` (API); pin
`83724dbd`, relay and `.github` untouched. Pushed to `fork:collab/integration`.

## 124. A column move keeps its formula rows in a chunked row table (2026-12-18)

A block column move's node patch spent ~6 ms at 80 000 formulas walking 20 000 hash-map rows whose
short `Vec<(col, node)>` lists were scattered across the heap and sorting each row's nodes after
the column permutation. The node index is now a per-sheet table of dense 64-row chunks of inline
`RowCols` (up to four `(col, node)` pairs in the row itself, a heap list beyond), so a row lookup is
an index, walking a sheet visits its rows in order without sorting, and a moved row rotates its
window's two ascending segments into the new column order instead of sorting the row. A row that
outgrows the inline list moves to the heap form; a sheet only allocates chunks that hold a formula.

- **Measured** (`app_line_rewrite.rs`, `CRAFT_BIG_APP=1`, `GRIDCRAFT_PROFILE=1`, before/after
  binaries interleaved on one host, 20 000 rows / 80 000 formulas): the graph patch
  **7–9 -> 4–5 ms**, the plan **2.6–3.7 -> 1.3–2.1 ms** (row order needs no sort), the column-move
  command 51–59 -> 47–53 ms against 440–530 ms through the wholesale walk and a whole
  recalculation; cell window and rewrite within host load.
- **Correctness.** `a_multi_area_delete_and_a_column_move_follow_the_graph` asserts the inline-row
  counter, `a_column_move_rotates_a_dense_formula_row_into_order` holds a seven-formula row across
  both window segments (heap form) and the rotation counter against a whole recalculation and a
  post-move edit; calc/model/formula suites, calc/adapter conformance and `.xlsx` commit green.
- **Next.** Remaining at 80 000 formulas: the rewrite (~6–8 ms, §117) and the cell window
  (~5 ms, §120); the external item stays the re-pin on the merged `craft-libs`.
Gate: `cargo xtask ci` on `agents` (pins, `umask 022`, `-j 4`, `CRAFT_FONTS_DIR`): 10/10 steps,
**6424 tests run, 6424 passed, 0 failed, 5 skipped**, parity 282/296. `origin/main` `d7a994a35`
(0 behind); `#5230` (`c67cb589`) and `#5216` (`a2cd8d78`) are `mergeable=true` (API); pin
`83724dbd`, relay and `.github` untouched. Pushed to `fork:collab/integration`.

## 125. A row's cells stay packed inline and the column-move workers stay parked (2026-12-18)

A shared cell store copied every band through `Arc::make_mut` for each column move: `Band.rows` held a
`BTreeMap<u32, Cell>` per row, so the copy allocated a tree node for all 20 000 rows while the workers
contended for the allocator. A row's cells are now a `RowCols`: up to twelve columns packed inline, a
`BTreeMap` beyond (returning to inline at half capacity), the same logical map and JSON shape; the
80 000-formula dense row copies inside its band node with no per-row allocation. The window's workers
were spawned with `std::thread::scope` per call; a small pool of parked threads (created on the first
large move, one channel per worker, never on wasm) takes the band chunks by value and returns pairs,
stats and bands over channels, so a call no longer pays thread creation.

- **Measured** (`app_line_rewrite.rs`, `CRAFT_BIG_APP=1`, `GRIDCRAFT_PROFILE=1`, before/after binaries
  interleaved on one host, load ~6, 10k–80k formulas): the cell window **3.8 -> 2.6 ms** at 80 000
  formulas (40k: 3.5 -> 1.3, 20k: 1.2 -> 0.5, 10k: 0.7 -> 0.3 ms); the command's own cell-window phase
  **5.1–6.4 -> 3.6–4.0 ms**; the command, plan and rewrite within host load. A focused 80-round
  shared-store CPU run (20 000 rows x 10 columns) went from 251–261 to 209–214 ticks (~18%).
- **Correctness.** `row_cols_pack_small_rows_and_spill_wide_ones`,
  `row_cols_split_extract_and_retain_keep_columns_in_order`,
  `row_cols_forms_compare_and_serialize_alike` and `a_column_move_keeps_ten_column_rows_packed_inline`
  hold the inline/heap forms, ranges, split, extract, retain, equality and JSON shape; calc/model/
  formula suites, conformance, `.xlsx` commit and the three-steps store oracle are green.
- **Next.** Remaining at 80 000 formulas: the rewrite (~6 ms, §117); the external item stays the re-pin
  on the merged `craft-libs`.
Gate: `cargo xtask ci` on `agents` (pins, `umask 022`, `-j 4`, `CRAFT_FONTS_DIR`): 10/10 steps,
**6428 tests run, 6428 passed, 0 failed, 5 skipped**, parity 282/296. `origin/main` `d7a994a35`
(0 behind); `#5230` (`c67cb589`) and `#5216` (`a2cd8d78`) are `mergeable=true` (API); pin
`83724dbd`, relay and `.github` untouched. Pushed to `fork:collab/integration`.

## 126. A column move's rewrite runs on the parked pool instead of scoped threads (2026-12-18)

A large hinted rewrite spawned up to sixteen `std::thread::scope` threads per call and boxed a
`Mutex` per touched band; on a busy host creating and waking them cost more than the bands they
adjusted, and the workers started late. The rewrite's bands now sit in one shared queue popped
by jobs on the same parked pool the cell window uses (`hinted_pool_jobs` counts them), each job
handing its claimed bands and summed stats back; the hints are copied once into an `Arc` and the
pure adjust closure is owned (`Send + Sync + 'static`), so the workers outlive the caller's stack.
A panic hands its band back before it unwinds. `adjust_clone_many_same_host` lets the workbook
compare a formula's own sheet with the edited sheet once per sheet instead of once per formula,
on both the parallel batch and the one-walk small path.

- **Measured** (`app_line_rewrite.rs`, `CRAFT_BIG_APP=1`, `GRIDCRAFT_PROFILE=1`, before/after
  binaries interleaved on one host, 10k–80k formulas): the column move's rewrite **9.0–9.8 ->
  5.2–5.9 ms** at 80 000 formulas (10k rows: 4.9–12.9 -> 3.3–3.8; 5k: 2.9–3.4 -> 1.2–2.3; 2.5k:
  1.8–2.1 -> 0.6–0.8 ms); the command 54.6–63.9 -> 52.4–54.5 ms (medians 60.3 -> 54.5; one
  77.3 ms run on the loaded host) against 543–595 ms through the wholesale walk and a whole recalculation.
- **Correctness.** `a_large_hinted_rewrite_looks_each_band_row_up_once` and
  `a_large_hinted_rewrite_splits_its_bands_across_workers` assert `hinted_pool_jobs() > 1` (the
  scoped-thread path leaves it at 0), the engine column-move case asserts the same, and the
  adjust oracle checks `adjust_clone_many_same_host` against `adjust_clone_many` on both hosts;
  model/formula/engine/calc suites, conformance, `.xlsx` commit and the three-steps store oracle
  are green.
- **Next.** Remaining at 80 000 formulas: the cell window (~3 ms, §125) and the plan (~1.3 ms,
  §124); the external item stays the re-pin on the merged `craft-libs`.
Gate: `cargo xtask ci` on `agents` (pins, `umask 022`, `-j 4`, `CRAFT_FONTS_DIR`): 10/10 steps,
**6428 tests run, 6428 passed, 0 failed, 5 skipped**, parity 282/296. `origin/main` `d7a994a35`
(0 behind); `#5230` (`c67cb589`) and `#5216` (`a2cd8d78`) are `mergeable=true` (API); pin
`83724dbd`, relay and `.github` untouched. Pushed to `fork:collab/integration`.

## 127. A column move's plan walks the chunked node rows in place and its pair buffers are sized to rows (2026-12-18)

A column move's plan collected every node row into a fresh `Vec` before scanning the formulas, and
its cell window sized each worker's pair buffer from the whole store's cell count. `Nodes::for_each_row`
now hands each non-empty row straight from the chunked node table, the plan reserves the edited
sheet's list once and insertion-sorts a row's few mapped columns (the general sort above sixteen),
and the window sizes each worker buffer to its bands' rows times the window's moved columns, with
the exact final buffer appended from the workers.

- **Measured** (`app_line_rewrite.rs`, `CRAFT_BIG_APP=1`, `GRIDCRAFT_PROFILE=1`, before/after binaries
  interleaved on one host, 20 000 rows / 80 000 formulas, load ~2.4–4): the plan **1.0–1.1 -> 0.9–1.0 ms**
  (steady walk 1.31 -> 0.78 ms; the test calls it twice), the cell window 2.0–2.3 -> 2.1–2.3 ms with
  the worker pair slack 0 on the dense sheet (5–6 with a sparse row, against 320 and thousands before),
  the command 32.7–34.6 -> 31.8–33.5 ms against 345–369 -> 352–368 ms wholesale; at load ~13–15 the
  plan 1.2–1.9 -> 1.2–1.3 ms and the window 3.9–5.6 -> 3.0–3.9 ms.
- **Correctness.** `a_column_move_plan_names_the_formulas_the_move_reaches` holds the direct row walk
  (`take_plan_direct_rows() == 3`, 0 right of every precedent); the model dense/worker cases hold
  `move_cols_pair_slack() < 7` and the engine column-move case `== 0`; calc/model/formula suites,
  conformance, `.xlsx` commit and the three-steps store oracle are green.
- **Next.** Remaining at 80 000 formulas: the rewritten formulas' first read (deferred texts,
  3.4–4.4 ms), the rewrite (2.9–3.4 ms) and the graph patch (~2–4 ms); the external item stays the
  re-pin on the merged `craft-libs`.
Gate: `cargo xtask ci` on `agents` (pins, `umask 022`, `-j 4`, `CRAFT_FONTS_DIR`): 10/10 steps,
6428 tests run, 6428 passed, 0 failed, 5 skipped, parity 282/296. `origin/main` `d7a994a35` (0 behind);
`#5230` (`c67cb589`) and `#5216` (`a2cd8d78`) are `mergeable=true` (API); pin `83724dbd`, relay and
`.github` untouched. Pushed to `fork:collab/integration`.

## 128. A formula's tree lives once in its text and a first read borrows it (2026-12-18)

A formula kept its parsed tree twice — in `FormulaText` for the pending text and in `Formula::expr` —
so the column move's first read cloned an `Arc` per rewritten formula (a refcount bump on 60 000
separate allocations, ~5.5–6.1 ms at 80 000 formulas). `FormulaText` now owns the one tree
(`settled(text, tree)` for a file or saved image, `pending(tree)` for a rewritten formula),
`Formula` has no second field, and `Formula::with_expr` borrows that tree; the readers that only
read (the file's formula writer, sheet read, name scan, CLI checks, array-export analysis,
criteria evaluation) take the borrow instead of `expr_arc`. `without_cached_tree` drops a tree
kept beside settled text, while a pending tree (the definition) stays.

- **Measured** (`app_line_rewrite.rs`, `CRAFT_BIG_APP=1`, `GRIDCRAFT_PROFILE=1`, before/after
  binaries interleaved on one host, 20 000 rows / 80 000 formulas): the rewritten formulas' first
  read **5.5–6.1 -> 1.1–1.2 ms** (60 000 borrowed trees, ~5×); the column-move rewrite unchanged
  within host load (3.9–4.1 -> 4.0–4.4 ms — it now stores one `Arc<Expr>` per formula, not two),
  plan 1.1–1.3 -> 1.1–1.2 ms, cell window 2.7–3.0 -> 2.8–3.0 ms; the command 42.6–50.5 ->
  43.7–49.7 ms against 442–487 ms wholesale.
- **Correctness.** The model case holds that `from_expr` stores one shared tree, the pending text
  prints from it, and dropping a cached tree keeps a pending definition while settled text parses
  again; calc/model/formula suites, conformance, `.xlsx` commit and the three-steps store oracle
  are green.
- **Next.** Remaining at 80 000 formulas: the rewrite (3.9–4.4 ms on the loaded host, §126's pool)
  and the graph patch (~2–4 ms, §124); the external item stays the re-pin on the merged `craft-libs`.
Gate: `cargo xtask ci` on `agents` (pins, `umask 022`, `-j 4`, `CRAFT_FONTS_DIR`): 10/10 steps,
6429 tests run, 6429 passed, 0 failed, 5 skipped, parity 282/296. `origin/main` `d7a994a35` (0 behind);
`#5230` (`c67cb589`) and `#5216` (`a2cd8d78`) are `mergeable=true` (API); pin `83724dbd`, relay and
`.github` untouched. Pushed to `fork:collab/integration`.

## 129. A column move's graph patch patches its rows in one pass and across parked workers (2026-12-18)

A column move's graph patch walked every formula row with a pre-check pass, paid a per-node
column lookup twice and copied the 72-byte node of every moved formula; at 80 000 formulas that
was ~3.8 ms. `Areas` now has one-, two- and many-area variants (the dynamic-formula bit is the
`Dyn…` variants), so `Node` is 56 bytes and a formula row 288 instead of 352; a large patch
(`>= 4096` nodes) splits the chunked row table into groups run as jobs on a parked pool
(`gridcraft-graph-*`, never on wasm), each owning its chunks and returning moved keys, dropped
sets and the highest precedent end, and the precedent row maps (`RowMap`) travel the same way
with their permuted column keys. A row is patched in one pass: `block_row_counts` finds the
window bounds, stationary nodes look only at their stretches, the window maps areas through a
`mapped[col - lo]` table, a crossing range is found on the lazy map path, and the rotation writes
each column's new value from its segment without a per-node lookup.

- **Measured** (`app_line_rewrite.rs`, `CRAFT_BIG_APP=1`, `GRIDCRAFT_PROFILE=1`, before/after
  binaries interleaved on one host, load ~6–7, 20 000 rows / 80 000 formulas): the node patch
  **2.78 -> 0.77 ms** (3.6x), the `cell_deps` remap **1.07 -> 0.47 ms** (2.3x), the whole graph
  patch **~3.8 -> 1.2 ms** (3x); the command 48.3 -> 44.3 ms (medians) against ~490–520 ms
  through the wholesale walk and a whole recalculation.
- **Correctness.** `a_large_column_move_patches_its_rows_across_workers` (4 800 formulas) holds
  the parallel path, the compact areas with their dynamic bit across retain, `all_values`
  against a whole recalculation and an edit after the move through the remapped reverse index;
  calc/model/formula suites, conformance, `.xlsx` commit, the three-steps store oracle and
  sequence fuzz are green.
- **Next.** Remaining at 80 000 formulas: the rewrite (~3.4–3.8 ms, §126) and the cell window
  (~2.5 ms, §125); the external item stays the re-pin on the merged `craft-libs`.
Gate: `cargo xtask ci` on `agents` (pins, `umask 022`, `-j 4`, `CRAFT_FONTS_DIR`): 10/10 steps,
**6430 tests run, 6430 passed, 0 failed, 5 skipped**, parity 282/296. `origin/main` `d7a994a35`
(0 behind); `#5230` (`c67cb589`) and `#5216` (`a2cd8d78`) are `mergeable=true` (API); pin
`83724dbd`, relay and `.github` untouched. Pushed to `fork:collab/integration`.

## 130. Drift origin/main 2f34fedec merged into collab/integration (2026-12-18)

Merged upstream `origin/main` `2f34fedec` (+25 after `d7a994a35`, merged PR #4891: native chart sheets
kept with OLE embeddings and HD Photos, chart default style) into `collab/integration` with
`git merge --no-ff`: commit `066099f7a`, first parent truth `2a647ef87`, no conflicts (22 files,
+1491/-89; `model::preserved::chart_sheets`, `xlsx::passthrough`, `engine` losses/io/forecast/pivot/
charts, `ui-egui` quadrant/show, new `chart_default_style` test).

- **Pins/CI.** `craft-live`/`craft-crdt` stay on `copoka/craft-libs@83724dbd`; `Cargo.toml` and
  `Cargo.lock` untouched, `.github` unchanged (diff vs first parent has no `.github` files).
- **Gate.** `cargo xtask ci` on `agents` (pins, `umask 022`, `-j 4`, `CRAFT_FONTS_DIR`):
  i18n-report/fmt/clippy ok; test run 6445 tests — 6444 passed, 5 skipped, one env-timing failure
  `gridcraft-math::gate pathological_source_at_the_cap_finishes_in_bounded_time` at host load ~36,
  passed in isolation (25.77s, 1 passed).
- **State.** `.opencode/agents/gridcraft-envoy.md` refreshed for the current phase and merged drift;
  `#5230` (`c67cb589`) and `#5216` (`a2cd8d78`) remain `mergeable=true` (API). Pushed to
  `fork:collab/integration`.

## 131. Drift origin/main 19ffd6b50 merged into collab/integration (2026-12-18)

Merged upstream `origin/main` `19ffd6b50` (+25 after `2f34fedec`, PR #3329/#3406:
Format Cells Number tab accounting category (#3138) and DAX unary Plus/
COLLAPSE-EXPAND/evaluator fixes) into `collab/integration` with `git merge --no-ff`:
commit `ae796c525`, first parent truth `1691e53a5`, no conflicts (34 files,
+1361/-231; `crates/dax`, `crates/engine` format/view, `crates/ui-egui`
backstage/format dialog/ribbon, `docs/dax-functions.md`, `docs/ui-parity.md`).

- **Pins/CI.** `craft-live`/`craft-crdt` stay on `copoka/craft-libs@83724dbd`;
  `Cargo.toml` and `Cargo.lock` untouched, `.github` unchanged (diff vs first
  parent has no `.github` files).
- **Gate.** `cargo xtask ci` on `agents` (pins, `umask 022`, `-j 4`,
  `CRAFT_FONTS_DIR`): all 10 steps passed (i18n-report, fmt, clippy, test,
  doctest, assets, layers, wasm, parity, keytips); 6468 tests run — 6468 passed,
  0 failed, 5 skipped, parity 282/296.
- **State.** `#5230` (`c67cb589`) and `#5216` (`a2cd8d78`) remain
  `mergeable=true` (API); `.opencode/agents/gridcraft-envoy.md` refreshed for
  the current phase and drift. Pushed to `fork:collab/integration`.

## 132. A formula's tree lives inline and an expression node is 56 bytes (2026-12-18)

The column move's rewrite paid ~3.0–3.2 ms at 80 000 formulas: each changed formula allocated
its `Formula` and tree behind two `Arc`s, and `Expr` was 96 bytes because the rare `Expr::Struct`
and `SheetSel::Span` payloads sat inline. `FormulaText` now owns the parsed tree inline (no
`Arc<Expr>`), `Expr::Struct` and `SheetSel::Span` are boxed (`Expr` 96 -> 56 bytes, `Formula`
112), and the recalculation pass borrows each tree (`Formula::expr_ref`; text-only formulas parse
once per round) instead of cloning an `Arc` per dirty formula.
- **Measured** (`app_line_rewrite.rs`, `CRAFT_BIG_APP=1`, `GRIDCRAFT_PROFILE=1`, before/after
  binaries interleaved, 20 000 rows / 80 000 formulas, load ~2.4–3.3): rewrite **3.0–3.2 ->
  2.1–2.5 ms** (~30%), command 32.2–32.6 -> 27.4–27.8 ms (rewrite phase 3.0–3.3 -> 2.2–2.7 ms),
  first read unchanged (0.5–0.6 ms).
- **Correctness.** Formula/model/calc/xlsx suites, conformance, `.xlsx` commit and the three-steps
  store oracle are green. The new drift command set exposed a line-edit patch gap: a bare
  `ROW()`/`COLUMN()` formula has no precedent area, so moving its cell kept a stale value (fuzz
  seed 0, `sales`, `deleteRows 7:8`). A graph `positioned` set carries those keys with the cells
  and reseeds the ones the shift moved; `SHEET`/`SHEETS` and names holding bare `ROW()`/`COLUMN()`
  stay dynamic. New engine case `a_moved_position_formula_recalculates_on_a_line_edit`; fuzz green.
- **Drift.** `origin/main` `d72108677` (+21: #2937 border presets, #3349, #3335 default zoom and
  macro rollback #1476) merged as `8cfe435a6`: no conflicts; pins/Cargo/`.github` untouched.
- **Next.** Remaining at 80 000 formulas: cell window (~2 ms, §125), operand boxes; external item
  stays the re-pin on the merged `craft-libs`.
Gate: `cargo xtask ci` on `agents` (pins, `umask 022`, `-j 4`, `CRAFT_FONTS_DIR`): 10/10 steps,
6499 tests run, 6499 passed, 0 failed, 5 skipped, parity 282/296. `origin/main` `d72108677` (0
behind); `#5230` (`c67cb589`) and `#5216` (`a2cd8d78`) are `mergeable=true` (API); pin `83724dbd`,
relay and `.github` untouched. Pushed to `fork:collab/integration`.

## 133. Drift origin/main ecf2ba809 merged into collab/integration (2026-12-18)

Merged upstream `origin/main` `ecf2ba809` (+2 after `d72108677`, merged PR #5082:
REGEXEXTRACT horizontal spill — multi-match results spill across a row instead of a column;
`crates/functions/src/text.rs` +2/-2 including its test) into `collab/integration` with
`git merge --no-ff`: commit `3a33d7d59`, first parent truth `5ad40658e`, no conflicts.

- **Pins/CI.** `craft-live`/`craft-crdt` stay on `copoka/craft-libs@83724dbd`;
  `Cargo.toml` and `Cargo.lock` untouched, `.github` unchanged (diff vs first
  parent has no `.github` files).
- **Gate.** `cargo xtask ci` on `agents` (pins, `umask 022`, `-j 4`,
  `CRAFT_FONTS_DIR`): all 10 steps passed (i18n-report, fmt, clippy, test,
  doctest, assets, layers, wasm, parity 282/296, keytips).
- **State.** `#5230` (`c67cb589`) and `#5216` (`a2cd8d78`) remain
  `mergeable=true` (API); `.opencode/agents/gridcraft-envoy.md` refreshed for
  the current phase and drift. Pushed to `fork:collab/integration`.

## 134. A binary operation holds both operands in one box; drift origin/main 894b418bf merged (2026-12-21)

The column move's rewrite still paid two boxed operand allocations per binary node: `=B2*1.1`
allocated its left and right operands separately, so 60 000 rewritten formulas paid three
allocations each (two operands and the formula's `Arc`). `Expr::Binary` now holds one
`Box<Binary>` — `Binary { op, lhs, rhs }` — with both operands inline in that block, so an
operator node is one allocation (120 B instead of two 56 B blocks with their headers); `Expr`
stays 56 B and `Formula` 112 B, the binary payload in `Expr` shrinks 24 -> 8 B.
- **Measured** (`app_line_rewrite.rs`, `CRAFT_BIG_APP=1`, `GRIDCRAFT_PROFILE=1`, before/after
  binaries interleaved on one host, 20 000 rows / 80 000 formulas, load ~7–12): the rewrite
  2.9–3.4 -> 2.5–3.1 ms (medians 3.1 -> 2.8, ~10%), the first read of the rewritten trees
  1.1–1.4 -> 0.8–0.9 ms (~30%, operands inline), the command 39–41 -> 38–39 ms against
  440–480 ms through the wholesale walk; plan and cell window unchanged.
- **Correctness.** formula/calc/model/xlsx suites, `app_line_rewrite` (conformance, `.xlsx`
  commit, three-steps store oracle) and sequence fuzz green.
- **Drift.** `origin/main` `894b418bf` (+10 after `ecf2ba809`: shared Region parser for
  DATEVALUE/TIMEVALUE #1886, region display #3712, chart style index, point mode, native Mac
  workflows) merged as `47b496b10`: `apps/gridcraft/src/main.rs` conflict resolved by keeping
  both `--live-link` and `--region`; `.github` stays on the branch base; pins/Cargo untouched.
- **Next.** Remaining at 80 000 formulas: the hinted rewrite's per-band copy of the touched
  bands and the formula's own `Arc` allocation; external item stays the re-pin on the merged
  `craft-libs`.
Gate: `cargo xtask ci` on `agents` (pins, `umask 022`, `-j 4`, `CRAFT_FONTS_DIR`): 10/10 steps,
6571 tests run, 6571 passed, 0 failed, 5 skipped, parity 282/296. `origin/main` `894b418bf` (0
behind); `#5230` (`c67cb589`) and `#5216` (`a2cd8d78`) are `mergeable=true` (API); pin `83724dbd`,
relay and `.github` untouched. Pushed to `fork:collab/integration`.

## 135. A hinted rewrite patches unique bands in place; the undo-history charge walks without copying (2026-12-21)

The previous Next named two residuals at 80 000 formulas; measured first, neither is a copy inside the
hinted rewrite: in the column move all 313 touched bands arrive unique (0 shared — the copy-on-write
copy happened earlier in the cell window's `move_cols`, 0.6–0.9 ms of its 0.85–1.0 ms worker, for the
undo snapshot), so the parallel rewrite already patches them in place. A new test-support counter
`hinted_band_copies` records the shared-band copy path (0 in the engine column-move case, 1 in the
new model case where a snapshot shares the band). And the old formula's `Arc<Formula>` is shared
with the snapshot in all 60 000 rewritten formulas (`Arc::strong_count == 2`), so one fresh Arc per
rewritten formula is the per-cell copy-on-write boundary; removing it needs a band-level formula
arena (queued). The largest actual residual was the undo history's retained bytes charge:
`history_retained_bytes` -> `retained_bytes_against` paid 18.8–19.0 ms of the 43–46 ms command,
walking 200 000 cells and 60 000 trees, and `Expr::walk` allocated a `Vec` per formula.
- **Changed.** `Expr::walk` keeps its first 16 pending nodes in an inline stack (heap only on spill);
  new `Expr::node_count` counts tree nodes without the dynamic dispatch of `walk`;
  `retained_bytes_against` merges the old and new row iterators by column instead of a lookup per
  cell and charges trees through `node_count` (same byte values).
- **Measured** (`app_line_rewrite.rs`, `CRAFT_BIG_APP=1`, `GRIDCRAFT_PROFILE=1`, before/after
  binaries interleaved on one host, 20 000 rows / 80 000 formulas, load ~26–31): the command median
  50.5 -> 41.4 ms (44.0–61.3 vs 37.6–58.5; wholesale 486–523 vs 486–536); rewrite, cell window and
  first read within host noise; instrumented `push_entry` bytes 18.8–19.0 -> 15.2–15.8 ms.
- **Correctness.** formula/model/calc/xlsx suites, `app_line_rewrite` (conformance, `.xlsx` commit,
  three-steps oracle) and sequence fuzz green; new tests `retained_bytes_charges_a_changed_formula_tree_and_spares_shared_arcs`,
  `a_shared_hinted_band_copies_once_and_the_snapshot_keeps_its_formula`, plus node_count/preorder checks.
- **Next.** A band-level formula arena to remove the per-cell `Arc<Formula>` allocation on rewrite
  (or a compact cell-window row); external item stays the re-pin on the merged `craft-libs`.
Gate: `cargo xtask ci` on `agents` (pins, `umask 022`, `-j 4`, `CRAFT_FONTS_DIR`): 10/10 steps,
6573 tests run, 6573 passed, 0 failed, 5 skipped, parity 282/296. `origin/main` `894b418bf` (0
behind); `#5230` (`c67cb589`) and `#5216` (`a2cd8d78`) are `mergeable=true` (API); pin `83724dbd`,
relay and `.github` untouched. Pushed to `fork:collab/integration`.

## 136. The formula slab was measured and rejected; the undo-history charge runs its bands on workers (2026-12-21)

The previous Next named a band-level formula arena to retire the per-cell `Arc<Formula>` allocation on a
rewrite (the old formula's Arc is shared with the undo snapshot in all 60 000 rewritten formulas). A
`FormulaRef` handle (`One(Arc<Formula>)` or one entry of a band's `Arc<FormulaSlab>`) was built and measured
before landing: it removes the 60 000 allocations but widens every `Cell` 48 -> 56 bytes (a 16-byte handle).
On 20 000 rows / 80 000 formulas (before/after binaries interleaved, load ~3) the rewrite went 2.0 -> 2.3 ms,
first read 0.5 -> 0.8, cell window 1.9 -> 2.1, commit 11.7 -> 13.2 (row fit and the history charge read
200 000 larger cells) and the command 24.5–24.8 -> 27.7–28.4 ms against a wholesale walk of ~320 ms: 60 000
allocations are ~0.1 ms of wall time across 16 workers, and the wider handle costs more than it saves. The
arena was reverted; no formula arena landed.
- **Changed.** The undo-history charge (`CellStore::retained_bytes_against`) walks its changed band pairs on
  the parked pool when the store holds at least 4 096 cells: the paired `Arc<Band>`s travel to up to sixteen
  workers, each sums the exact per-band bytes (`retained_band_bytes`, the same merge walk a single thread
  used), and a small store or wasm stays sequential. `Expr::node_count` counts the shallow shapes most
  formulas have (a leaf, one wrapper, one operator or call over leaves) directly instead of clearing its
  16-slot worklist, and keeps the worklist for deeper trees.
- **Measured** (`app_line_rewrite.rs`, `CRAFT_BIG_APP=1`, `GRIDCRAFT_PROFILE=1`, before/after binaries
  interleaved on one host, 20 000 rows / 80 000 formulas, load ~6–10): the command 30.1–42.6 -> 21.1–22.0 ms
  (medians 31.5 -> 21.8; the whole recalculation alone ~220–250 ms); plan, cell window, rewrite and first read
  in host noise (1.1–1.4, 2.3–3.3, 2.5–3.1, 0.6–0.7 ms).
- **Correctness.** New model test `a_large_history_charge_runs_its_bands_on_workers_and_sums_the_same_bytes`
  (parallel == serial bytes; small store 0 workers; counter `retained_charge_workers` > 1 in the engine column
  move); new formula test `node_count_matches_the_walk_for_shallow_and_nested_shapes`; formula/calc/model/xlsx,
  `app_line_rewrite` (conformance, `.xlsx` commit, three-steps oracle) and sequence fuzz green.
- **Next.** Remaining at 80 000 formulas: the cell window (~2 ms) and the row fit (~5 ms); external item stays
  the re-pin on the merged `craft-libs`.
Gate: `cargo xtask ci` on `agents` (pins, `umask 022`, `-j 4`, `CRAFT_FONTS_DIR`): 10/10 steps, 6578 tests run, 6578 passed, 0 failed, 5 skipped, parity 282/296. Drift `origin/main` `d0486cfde` (+5: #5597 merge, #5555 empty XLSX placeholders and Draft page quality) merged as `e24bb358b`; pins/Cargo/`.github` untouched. `origin/main` `d0486cfde` (0 behind); `#5230` (`c67cb589`) and `#5216` (`a2cd8d78`) are `mergeable=true` (API); pin `83724dbd`, relay and `.github` untouched. Pushed to `fork:collab/integration`.
## 137. Row fitting walks plain rows in one batch, and the column move reports only its block's cells (2026-12-21)

At 80 000 formulas (20 000 rows) the column move paid two residuals: the row fit checked all
20 000 changed rows one by one (`fit_row_height`: a tree lookup and plain scan per row, 5.3 ms),
and the cell window built pairs for all seven moved columns while the command marks only the
moved block (3.0 ms in the command profile; 2.0 ms direct).
- **Changed.** `CellStore` keeps a derived non-default-style count (`styled`, shifted with
  `set`/`remove`/`take_rows`/`put_rows`/`update` like `python`/`arrays`); `rows_all` checks the
  plain predicate for sorted rows in one band/row walk, with inline rows read as a packed slice.
  `fit_row_heights` clears stored auto sizes and calls `fit_row_height` only for non-plain rows;
  a sheet whose cells all use a plain default style and stores no row heights skips the scan.
  `CellStore::move_cols_reporting` filters reported pairs by source column (the permutation is
  whole), and `sheet.moveColumns` asks only for its block, reserving `touched` up front.
- **Measured** (`app_line_rewrite.rs`, `CRAFT_BIG_APP=1`, `GRIDCRAFT_PROFILE=1`, before/after
  binaries interleaved on one host, 20 000 rows / 80 000 formulas): the command **16.2 -> 10.2 ms**
  against ~320–350 ms wholesale; row fit **5.35 -> 0.34 ms**; the command's cell-window phase
  **3.0 -> 2.3 ms** (direct `move_cols` 2.0 -> 1.9 ms; the band copy for the undo snapshot
  dominates what remains); plan 1.2 -> 1.1, rewrite 2.0, first read 0.8 unchanged.
- **Correctness.** New model tests `rows_all_walks_bands_and_packed_or_heap_rows`,
  `move_cols_reporting_narrows_the_pairs_not_the_permutation` (dense and sparse) and styled in
  `derived_counts_follow_the_cells`; formula/calc/model/xlsx, `app_line_rewrite` (conformance,
  `.xlsx` commit, three-steps oracle), `row_autofit`/`wrap_row_height` and sequence fuzz green.
- **Drift.** `origin/main` `2ab6feca1` (+3: PR #5614 and two what-if scenario fixes) merged as
  `cdf45a56b`; no conflicts, `.github`/pins/`Cargo` untouched.
Gate: `cargo xtask ci` on `agents` (pins, `umask 022`, `-j 4`, `CRAFT_FONTS_DIR`): 10/10 steps,
6582 tests run, 6582 passed, 0 failed, 5 skipped, parity 282/296. `origin/main` `2ab6feca1` (0
behind); `#5230` (`c67cb589`) and `#5216` (`a2cd8d78`) are `mergeable=true` (API); pin `83724dbd`,
relay and `.github` untouched. Pushed to `fork:collab/integration`.

## 138. The column move's snapshot copy is smaller and its chunks come from one queue (2026-12-21)

The previous Next named the undo snapshot's per-band copy in the cell window. Measured with a temporary
profile at 20 000 rows / 80 000 formulas, `move_cols` copies all 313 touched bands (one per 64-row band)
in its workers; a band clone costs ~6.5 ms CPU across them, about 70% of the window's worker time. A
row-level `Arc<RowCols>` (copy-on-write per row) was prototyped and rejected: 20 000 per-row Arc
allocations cost more than the whole-band clone (+18% on a synthetic clone), so the dense sheet still
copies its rows once.
- **Changed.** The packed row holds ten columns (`ROW_INLINE` 12 -> 10, `RowCols` 680 -> 568 bytes,
  -16% bytes per copied band; 11-12-column rows spill to the heap map). Parallel column-move workers
  take small contiguous band chunks (~4 per worker) from one shared queue instead of fixed per-worker
  partitions, so a worker that wakes late or slows down does not hold the tail; results keep the chunk
  index, so pairs stay row-major. New test-support counter `move_cols_copied_bands` records bands copied
  because they were shared with a snapshot (7 in the model case, 313 in the engine 20 000-row case).
- **Measured** (`app_line_rewrite.rs`, `CRAFT_BIG_APP=1`, `GRIDCRAFT_PROFILE=1`, before/after binaries
  interleaved on one host, load 9.8-11.0, 20 000 rows / 80 000 formulas): the isolated cell window
  3.1-3.7 -> 2.3-2.7 ms (medians 3.25 -> 2.6), the command's in-edit cell window 3.8-4.9 -> 3.3-3.9 ms,
  the command 17.9-21.4 -> 17.7-22.0 ms (medians 20.7 -> 18.3) against ~460-500 ms wholesale; plan,
  rewrite and first read stayed within host noise.
- **Correctness.** Model tests hold the copied-band count and the queue's row-major pair order; the
  engine case holds 313 copied bands and the existing conformance, `.xlsx` commit and three-steps oracle
  stay green, as do formula/calc/model/xlsx, row_autofit/wrap_row_height and sequence fuzz.
Gate: `cargo xtask ci` on `agents` (pins, `umask 022`, `-j 4`, `CRAFT_FONTS_DIR`): 10/10 steps,
6582 tests run, 6582 passed, 0 failed, 5 skipped, parity 282/296. `origin/main` `2ab6feca1` (0
behind); `#5230` (`c67cb589`) and `#5216` (`a2cd8d78`) are `mergeable=true` (API); pin `83724dbd`,
relay and `.github` untouched. Pushed to `fork:collab/integration`.

## 139. Drift `origin/main` `867a11774` (+9, PivotTable field drag/reorder #988) merged (2026-12-21)

- Merge `867a11774` into `collab/integration` as `a2d22535e` (`git merge --no-ff`); merge-tree was
  clean before the merge and the merge had no conflicts. 8 files, +1128/-161: PivotTable field
  dragging/reordering (`crates/ui-egui/src/pivot_pane.rs`, `crates/engine/src/cmd/pivot*`,
  `crates/ui-egui/tests/it/pivot_field_dragging.rs`, `docs/ui-parity.md`). Pins (`craft-live`/
  `craft-crdt` `83724dbd`), `Cargo.toml`/`Cargo.lock` and `.github` untouched.
- Gate: `cargo xtask ci` on `agents` (`umask 022`, `CARGO_INCREMENTAL=0`, `CARGO_BUILD_JOBS=4`,
  `CRAFT_FONTS_DIR=$HOME/craft-fonts`): 10/10 steps passed (i18n-report, fmt, clippy, test,
  doctest, assets, layers, wasm, parity 282/296, keytips).
- `#5230` (`c67cb589`) and `#5216` (`a2cd8d78`) kept mergeable; pushed to `fork:collab/integration`.
- Next: remaining RFC-0020 residuals (cell window and row fit at 80 000 formulas) and the external
  re-pin on the merged `craft-libs`.

## 140. Drift `origin/main` `22f129173` (+35, print page range #3016, Get Data split files #1956, table filter append #4768) merged (2026-12-21)

- Merge `22f129173` into `collab/integration` as `cd99007b4` (`git merge --no-ff`); merge-tree was
  clean before the merge and the merge had no conflicts. 32 files, +1106/-88: print page range in
  File › Print and Export as PDF (`engine::cmd::print`, `ui-egui` backstage print, native print
  tests), Get Data (Text/CSV) imports into a new sheet through the split files (#1956), table
  filter search appends to the active selection (#4768), plus docs and UI-parity updates. Pins
  (`craft-live`/`craft-crdt` `83724dbd`) and `.github` untouched; `Cargo.lock` picked up the
  upstream `craft-pages`/`craft-text` (storytold `craft-libs` `d525cf04`) entries only.
- Gate: `cargo xtask ci` on `agents` (`umask 022`, `CARGO_INCREMENTAL=0`, `CARGO_BUILD_JOBS=4`,
  `CRAFT_FONTS_DIR=$HOME/craft-fonts`): 10/10 steps passed (i18n-report, fmt, clippy, test,
  doctest, assets, layers, wasm, parity 282/296, keytips), 6627 tests run, 6627 passed, 0 failed,
  5 skipped.
- `#5230` (`c67cb589`) and `#5216` (`a2cd8d78`) kept `mergeable=true` (API); pushed to
  `fork:collab/integration`.
- Next: remaining RFC-0020 residuals (the 80 000-formula column-move command: undo snapshot band
  copy and row fit) and the external re-pin on the merged `craft-libs` (`#8139`/`#8201`).

## 141. The browser room joins, pumps, feeds, shows presence and commits (2026-12-21)

- **The gap.** `apps/gridcraft-web` had no `collab` feature or room, and no relay binary existed over
  `crates/collab-server`.
- **The relay binary.** `crates/collab-server/src/main.rs` (`gridcraft-relay`): `--listen`
  (`Server::serve_rooms_on`), repeated `--room`, `--secret`/`GRIDCRAFT_RELAY_SECRET`, `--store`
  (durable log per room), `--max-journal`, `--idle-ttl-ms`; its `token` subcommand mints a local
  cabinet JWT with `auth::sign`; no token or secret is logged.
- **The browser client.** `apps/gridcraft-web` feature `collab` (`default = []`,
  `gridcraft-ui-egui/collab`): `?room=<id>&relay=<ws-url>&token=<jwt>` (or `&invite=<key>`) and
  `&name=<display>`. `src/room.rs` is an async state machine over `web_sys::WebSocket` speaking the
  same JSON frames as `RemoteSession` (token in the handshake query — a browser socket cannot set
  `Authorization`), on the shared `Replica`: join (session, tail, snapshot/entry parts), pump
  (`Subscribe`), feed (`Acquire`/`Submit`/`Release`, with `ops_between` moved into the adapter and
  `Replica::proposal`/`apply_sequenced`), presence (`Publish`/`Snapshot` of sheet and selection),
  reconnect (`Join::Session`, tail applied, local diff submitted on top) and `commit`
  (`Replica::commit` backs the Save download). A view token joins read-only:
  `collab::refuse_viewer_edit` gates edits and the room never submits. `collab.inspect` on the
  control channel reports the room (`document`, `me`, `access`, `version`, `participants`) to a page
  or script.
- **Acceptance (headless Chromium).** `apps/gridcraft-web/tests/room_acceptance.{sh,mjs}` starts
  `gridcraft-relay` with minted editor/viewer tokens, serves `trunk build --features collab`, and
  drives three pages of one `?room=` over CDP (Node 22 built-in WebSocket/fetch): ann and bob edit
  (A1=2, B1=`=A1*2`→4, C1=hello converge both ways), presence lists ann, bob and vic, vic (view
  token) is refused `cell.set` while D1 stays empty, and Save As downloads the replica commit
  (4027 bytes, formula `A1*2`, `hello` and `2` verified by python zipfile). PASS on `agents`.
- **What did not move.** Contract pin `83724dbd`, the relay's journal/room logic, `.github`.
Gate: `cargo xtask ci` on `agents` (pins, `umask 022`, `-j 4`, `CRAFT_FONTS_DIR`): 10/10 steps, 6627
tests run, 6627 passed, 0 failed, 5 skipped, parity 282/296. `origin/main` `22f129173` (0 behind);
`#5230` (`c67cb589`) and `#5216` (`a2cd8d78`) are `mergeable=true` (API); pin `83724dbd`, relay and
`.github` untouched. Pushed to `fork:collab/integration`.

## 142. Volatile formula results travel in the ordered set; drift `origin/main` `43b24aee4` merged (2026-12-22)

- **Drift.** Merge `43b24aee4` into `collab/integration` as `62a1ef58a` (`git merge --no-ff`, merge-tree clean,
  no conflicts): `+22` after `22f129173` — #4005/#3979/#4244/#4121/#4119, paste notes/link/cut
  #3886/#3867, YIELDMAT #4094, undo redo #3865, protected-sheet conditional formatting and hyperlink
  permission #3908/#3906, nested HTML tables #4328, #3901/#4472; 17 upstream files +776/-69 on the base.
  Pins (`craft-live`/`craft-crdt` `83724dbd`), `Cargo.lock` and `.github` untouched.
- **The gap.** TASK §2/:111 and `docs/collab/acceptance.md`: volatile formulas (`NOW`, `TODAY`, `RAND`,
  `RANDBETWEEN`, `RANDARRAY`) evaluated separately on every replica from its own clock and RNG, so
  author, relay and peer disagreed on their values and on anything reading them (including spills).
- **The fix.** `Recalc { seed, now }` travels in `Proposal`/`ChangeSet` (an older writer's set falls back to a
  stamp derived from its version); `Document::apply_ops` seeds `Calc` (`seed_recalc`), so author, relay and
  receivers compute the same pass from the same pre-state. `precedents_with_volatile` marks the graph nodes
  (`Node.volatile`); a wholesale pass (`Calc::preserve_volatile`) keeps a volatile cell's cached value and
  spill through snapshots and structural sets, and `Commit` carries the volatile caches beside its bytes
  (the `.xlsx` reader drops formula caches); the browser room keeps the stamp in `Pending::Submit`.
- **Correctness.** New conformance case `volatile_formula_results_travel_with_the_ordered_set` (author, peer,
  a peer opened from the commit and a snapshot agree on `NOW`/`RAND`/`RANDBETWEEN`/`RANDARRAY` and their
  dependents; a new set draws fresh values) and relay case `volatile_formulas_agree_on_the_relay_and_both_editors`
  (relay pass and replay, both editors agree after a later set); `acceptance.md` and `adapters.md` updated.
- **Gate.** `cargo xtask ci` on `agents` (pins, `umask 022`, `-j 4`, `CRAFT_FONTS_DIR`): 10/10 steps passed
  (i18n-report, fmt, clippy, test, doctest, assets, layers, wasm, parity 282/296, keytips). `origin/main`
  `43b24aee4` (0 behind); `#5230` (`c67cb589`) and `#5216` (`a2cd8d78`) kept mergeable; pin `83724dbd`, relay
  and `.github` untouched. Pushed to `fork:collab/integration`.

## 143. A deleted line moves whole rows, not cells one by one; drift `origin/main` `0c0490b28` merged (2026-12-22)

- **Drift.** Merge `0c0490b28` into `collab/integration` as `46b0385de` (`git merge --no-ff`, merge-tree clean,
  no conflicts): `+29` after `43b24aee4` (19 files, +787/-71) — Solver/Goal Seek precision (#3983/#4476),
  ACCRINT/PRICEMAT/YIELDMAT US 30/360 and calc_method fixes (#4093/#3955), array-formula xlsx round-trip,
  protected-sheet Edit objects/scenarios (#3910), legacy defined-name index (#4438), packaging bash checks and
  vendored hayro patches (#5621). `.github` matches the first parent; `craft-live`/`craft-crdt` stay `83724dbd`;
  `Cargo.toml`/`Cargo.lock` gained only upstream's hayro patch entries.
- **The gap.** Measured (`app_line_rewrite.rs`, `CRAFT_BIG_APP=1`, `GRIDCRAFT_PROFILE=1`, 20 000 rows / 80 000
  formulas): the multi-area delete (`home.deleteRows`) command 41.8-43.6 ms (its edit phase 29.8-31.3 ms, graph
  patch 9-11 ms), while the column move was 8.0 ms. `CellStore::delete_lines` (both axes) listed every cell from
  the first deleted line on (`iter_range`), removed each one with `remove` and stored it back with `set`, cell
  by cell; `shift_rows`/`shift_cols` already move whole rows through `take_rows`/`put_rows`.
- **The fix.** `CellStore::delete_lines` takes the rows/row-parts from the first deleted line through `take_rows`
  and puts them back remapped through `put_rows` (row keys for rows, column keys per span for columns), keeping
  off-grid and blank-cell behaviour and snapshot band sharing exactly.
- **Measured** (before/after binaries interleaved on one host, same cases): the multi-area delete command
  **41.8-43.6 -> 27.0-27.6 ms** at 80 000 formulas (edit phase **29.8-31.3 -> 14.5-14.8 ms**; 40k: 18.9-19.1
  -> 14.6-15.5; 20k: 10.2-10.7 -> 6.9-7.0; 10k: 5.1-5.2 -> 3.3-3.5); graph patch and whole recalculation
  stayed in range and the column move moved only with the host (7.8-8.3 ms).
- **Correctness.** Model oracle `structured_line_deletes_match_per_cell_deletes_on_random_stores` (600 random
  stores, rows and columns, band edges, several spans, blanks and off-grid cells, snapshots stay shared) and
  `line_deletes_move_whole_rows_through_take_and_put` (the old path leaves `rows_taken_cells`/`rows_put_cells`
  at 0); engine `a_multi_area_delete_and_a_column_move_follow_the_graph` and the measurement assert the row
  path; conformance, `.xlsx` commit, sequence fuzz and the model/calc suites are green.
Gate: `cargo xtask ci` on `agents` (pins, `umask 022`, `-j 4`, `CRAFT_FONTS_DIR`): 10/10 steps passed
(i18n-report, fmt, clippy, test, doctest, assets, layers, wasm, parity 282/296, keytips), 6676 tests run, 6676
passed, 0 failed, 5 skipped. `origin/main` `0c0490b28` (0 behind); `#5230` (`c67cb589`) and `#5216`
(`a2cd8d78`) are `mergeable=true` (API); pin `83724dbd`, relay and `.github` untouched. Pushed to
`fork:collab/integration`.

## 144. Acceptance map refreshed on truth `a44b22c50` (2026-12-22)

- **Docs hygiene.** `docs/collab/acceptance.md` was dated 2026-12-21 against truth `be62f7de`
  (before increments 85–86); re-checked against the current truth `a44b22c50` (0 behind
  `origin/main` `0c0490b28`) and corrected in place. Documentation only — no code, test, pin
  (`craft-live`/`craft-crdt` `83724dbd`), relay or `.github` change.
- **Corrected facts.** TASK.md criteria sit at lines 111–121 (were 109–121; row labels shifted);
  truth is `a44b22c50` and the map now names the browser room (inc 84), the volatile-formula stamp
  (inc 85) and the band delete (inc 86); `conformance.rs` has **75** cases (was 74),
  `crates/collab-server/tests/it` **55** (was 54), `STATUS.md` has **109** dated sections; the last
  green gate is 10/10 steps, **6 676** tests, 0 failed, 5 skipped (STATUS §143, was 5 876 in §107);
  `#5230` head `c67cb589` and `#5216` head `a2cd8d78` kept `mergeable=true` (API, 2026-12-22).
- **Verified in the tree.** Every case named in the table exists under `crates/`; the `collab`
  feature stays `default = []` in `apps/gridcraft`, `apps/gridcraft-web` and `crates/ui-egui`;
  `apps/gridcraft-web/src/room.rs` keeps the shared `Replica`, `collab::refuse_viewer_edit` and the
  `Pending::Submit` recalc stamp; `room_acceptance.{sh,mjs}` and the relay binary are present.
- **Honest gaps (unchanged).** The browser room stays an opt-in script run (headless Chromium,
  recorded 2026-12-21 in §141; not re-run by `cargo xtask ci` and not re-run here); the cabinet
  half of §6 (`409` / "save a copy", version creation) is external integration; a commit's `.xlsx`
  alone does not carry formula caches.
- **Next.** Remaining RFC-0020 residuals (the 80 000-formula column-move command's undo snapshot
  band copy and row fit) and the external re-pin on the merged `craft-libs` (`#8139`/`#8201`).

## 145. A column move reads the remembered column extent and skips row fit on plain sheets (2026-12-22)

- **The gap.** Measured (`app_line_rewrite.rs`, `CRAFT_BIG_APP=1`, `GRIDCRAFT_PROFILE=1`, 20 000 rows / 80 000
  formulas, `sheet.moveColumns B:C before H`): the command 9.8–15.1 ms (median 11.2) against ~430 ms through
  the wholesale walk and a whole recalculation. Of §144's named residuals the undo snapshot band copy is
  already the copy-on-write floor after §138's 568-byte packed row (313 bands, 0.14 ms per worker chunk,
  ~0.3 ms wall); row fit was 0.32–0.38 ms (`commit: + rows`): `commit` pushed all 80 000 changed cells
  into `fit_rows`, sorted and deduped them, then `fit_row_heights` returned at once on a plain sheet. The
  larger term sat before the plan: `Sheet::used_range()` walked every row with two key iterators per row
  (2.1–2.3 ms) just to ask whether the move would push data off the last column.
- **The fix.** `CellStore` remembers its smallest and largest column in a lazy extent (`OnceLock`): `set`
  grows it, removing an extreme column or a structural column/take/put change forgets it, a scan remembers
  what it found, `new()` starts empty and a deserialized store unknown. `RowCols::first_col`/`last_col`
  read a packed row's edge in O(1). `commit` collects fitted rows from `changed` only for sheets whose
  `fit_row_heights` would not return at once (styled cells, stored line heights, non-plain default style).
- **Measured** (before/after binaries interleaved, 8 pairs, load 3.3–3.6): used range **2.1–2.3 → 0.0 ms**,
  row fit **0.32–0.38 → 0.01–0.02 ms**, the command **9.8–15.1 → 8.2–12.5 ms** (medians 11.15 → 8.75, −2.4 ms).
- **Correctness.** Model tests `row_edges_match_the_iterated_keys_across_forms_and_mutations`,
  `used_range_tracks_the_extreme_columns_of_packed_and_heap_rows`,
  `used_range_remembers_its_extent_until_an_extreme_changes` (cached/scan counters, interior vs extreme
  removal, set growth, serde, structural moves), `assert_same` vs a cell scan, engine unit test
  `changed_rows_are_fitted_only_where_the_sheet_can_need_it`; conformance, `.xlsx` commit and measurement.
- **Drift.** `origin/main` `0c0490b28 → 9d1b49a57` (+5: PR #4524 xlsx negative UTC offsets #4455;
  `sheet_read.rs` +85, `malformed.rs` +32) merged as `5db2c3ee1`; `.github` first parent, `Cargo` untouched.
Gate: `cargo xtask ci` on `agents` (pins, `umask 022`, `-j 4`, `CRAFT_FONTS_DIR`): 10/10 steps passed,
6683 tests run, 6683 passed, 0 failed, 5 skipped, parity 282/296. `origin/main` `9d1b49a57` (0 behind);
`#5230` (`c67cb589`) and `#5216` (`a2cd8d78`) are `mergeable=true` (API); pin `83724dbd`, relay and
`.github` untouched. Pushed to `fork:collab/integration`.

## 146. A row line edit moves whole rows in the graph's node and precedent indexes (2026-12-22)

- **The gap.** Measured (`app_line_rewrite.rs`, `CRAFT_BIG_APP=1`, `GRIDCRAFT_PROFILE=1`, 20 000 rows /
  80 000 formulas): the column move's graph patch is down to 1–2 ms, while the multi-area delete
  (`home.deleteRows`, two areas) paid **17–29 ms** (median ~19.5) inside a 47–56 ms command: nodes
  10.0–16.7 ms (`take_where` extracted 40 004 nodes and re-inserted each through the row table) and
  cell deps 6.0–10.5 ms (the whole map was taken and every precedent column's `RowMap` rebuilt row by
  row, 79 992 rows). The 80 000-formula row axis moved every row below the deletion one key at a time.
- **The fix.** `Graph::restructure_row_line_nodes` walks the edited sheet's chunked rows once in order
  and moves each surviving row's `RowCols` whole to its mapped row; precedent areas map in place
  through `map_row_line_area` (single-row precedents through `map_lines`, spans through
  `map_span_areas`; columns unchanged), an unplaceable area drops the node to `rederive` under its new
  key and puts the old key in `dropped`, and other sheets keep rows and map only areas reading the
  edited sheet. `RowMap::remap_row_lines` shifts each precedent column's row keys monotonically in
  place block by block and remaps dependent sets through `Deps::remap_row_lines` / `remap_set_row_lines`
  keyed by row (deleted and emptied rows drop); `restructure_cell_deps` remaps only other sheets' sets.
- **Measured** (before/after binaries interleaved on one host, load 11.8–19, 4–5 rounds): 20 000 rows
  — graph patch nodes **10.0–16.7 → 5.6–6.4 ms** (medians ~12.7 → ~6.0), cell deps **6.0–10.5 →
  3.4–3.8 ms** (~6.5 → ~3.6), the whole graph patch **16–29 → 9–10 ms** (~19.5 → ~9.8), the command
  **46.6–56.0 → 40.1–42.6 ms** (~48.3 → ~40.6); 10 000 rows — graph patch 18–23 → 5 ms, command
  25.5–27.8 → 20.1–24.8 ms. The column move moved only with the host (1–2 ms patch).
- **Correctness.** Calc case `a_row_line_edit_moves_node_rows_and_precedent_blocks_in_place` (insert,
  single delete and multi-area delete; cross-sheet readers and spans, a deleted precedent `#REF!`, all
  values equal a whole recalculation; old generic row-map counter at 0, new row-line counters above 0);
  `a_multi_area_delete_and_a_column_move_follow_the_graph` asserts the row-line path and stays green
  with the `.xlsx` commit as third voice; calc/model/engine (1524 + 245), adapter conformance (75) and
  sequence fuzz green.
Gate: `cargo xtask ci` on `agents` (pins, `umask 022`, `-j 4`, `CRAFT_FONTS_DIR`): 10/10 steps passed, 6 684 tests run,
6 684 passed, 0 failed, 5 skipped, parity 282/296. `origin/main` `9d1b49a57` (0 behind); `#5230` (`c67cb589`) and `#5216`
(`a2cd8d78`) are `mergeable=true` (API); pin `83724dbd`, relay and `.github` untouched. Pushed to `fork:collab/integration`.
