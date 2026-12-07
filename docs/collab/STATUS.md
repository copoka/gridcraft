# Status — adapter increment 1

The protocol history lives on `feature/realtime-collaboration` (36 sections, closed as adapter
source under ADR-0021 §3). This page is the short log of the app-side adapter that is being carved
out of that branch on a reachable fork base.

## §1. `crates/collab-adapter`: change sets for sheets, cells and merges (2026-12-07)

Base: fork `main` `640fbf22`. Branch: `collab/adapter-increment1`.

- New crate `crates/collab-adapter` (layer 4 in `xtask`): `SheetKey`, `ChangeSet`/`Op`,
  `Document::apply_ops`, `Replica::author`/`apply_remote`, per-actor undo/redo for cell writes.
- Sheet operations: rename (formula and defined-name references follow) and add. Cell writes use
  the formula-bar input rules; merges clear every cell but the anchor and unmerge removes the
  covering ranges. Every commit recalculates through `gridcraft_calc::Calc`, so dependent formulas
  agree on both replicas.
- Five scenarios ported from `crates/collab-client/tests/converge.rs` by name and assertion:
  two replicas converge on cells and formulas; a structural command lands on both; a viewer is
  refused locally and still receives; undo reverses only its actor's step; redo puts the step back.
  Extra cases: merge, add-sheet key stability, replay, version gap, undo conflict, wire round trip.
- `docs/collab/adapters.md` is preliminary until the `craft-libs` contracts are merged; nothing is
  pinned by this branch.
- Gate: `cargo xtask ci` was not run — the build host `agents` refused the configured key on
  2026-12-07 (`Permission denied (publickey,password)`, both key and password paths). The branch is
  ungated; CI on the PR is the next measurement. Follow-up queued: restore host access and re-run
  the gate on the branch head.
