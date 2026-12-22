# Acceptance — TASK.md's list mapped to evidence

`TASK.md`'s acceptance list (lines 111–121; the criteria were marked on 2026-12-14) was first
recorded on 2026-11-08 against the closed `feature/realtime-collaboration` branch
(`storytold/gridcraft#3613`, closed unmerged as the adapter source under ADR-0021 §3). This page is
the evidence map for the line that holds the work now: `fork:collab/integration` (2026-12-22, truth
`a44b22c50`, STATUS §143 — including the browser room of increment 84, the volatile-formula stamp
of increment 85 and the band delete of increment 86), with `origin/main` `0c0490b28` merged and 0
behind. It is documentation only — no code, test, pin (`craft-live`/`craft-crdt` `83724dbd`) or
`.github` change travels with it.

How to read a row: the evidence names the case (test function) and its file, the measurement where
one exists, and the dated `STATUS.md` section that recorded the increment. Every case is a real
Rust test over the real command surface and/or the real relay; none of them is a browser run (see
"What this map does not cover").

| TASK.md | Criterion | Evidence |
|---|---|---|
| :111 | Two or more clients edit one workbook at once | `crates/collab-adapter/tests/conformance.rs`: `three_clients_edit_different_cells_and_converge`, `three_clients_insert_and_delete_table_lines_and_converge`, `three_clients_move_sheets_and_keep_a_table_and_its_references`, `two_clients_write_through_one_relay_sequence`. Socket room: `crates/collab-server/tests/it/big_workbook.rs::the_ten_thousand_row_workbook_lives_in_a_socket_room` (two editors over one listener, `CRAFT_BIG_WORKBOOK=1`). STATUS §104, §90. Browser room: `apps/gridcraft-web/tests/room_acceptance.{sh,mjs}` drives headless Chromium (CDP) over two editor pages of one `?room=`: A1=2, B1=`=A1*2`→4, C1=hello converge both ways across the real relay. STATUS §141. |
| :112 | Cursors, selections and participants are visible | `crates/ui-egui/tests/it/collab_presence.rs`: `a_peer_frame_sits_on_their_cell`, `another_sheet_shows_no_frame`, `a_peer_that_leaves_takes_the_frame_with_them`, `the_panel_lists_the_rooms_peers_with_their_roles_and_colours`, `the_status_bar_names_the_live_room_or_the_reconnect`, `a_down_link_keeps_the_last_known_room_marked_stale`. Presence travel: `conformance.rs::presence_is_latest_wins_per_peer_and_kind`, `presence_never_touches_the_document_or_its_version`, `a_joining_peer_receives_the_presence_of_the_others`. STATUS §82 (sheet frames and colour), §89 (panel and stale notice). Browser room: the same acceptance script reads `collab.inspect` on both editors and the viewer page: the roster lists ann, bob and vic with their roles and places, published on the relay's presence surface. STATUS §141. |
| :113 | Formulas and values agree on every replica | `conformance.rs::two_replicas_converge_on_cells_and_formulas`, `a_warm_content_set_recalculates_its_own_group_and_the_commit_agrees`, `a_structural_set_follows_the_graph_and_the_commit_agrees`, `volatile_formula_results_travel_with_the_ordered_set` (`NOW`/`RAND`/`RANDBETWEEN`/`RANDARRAY` and dependents agree across author, peer, commit and snapshot); `crates/collab-server/tests/it/main.rs::volatile_formulas_agree_on_the_relay_and_both_editors` (the relay's own pass and replay); `crates/engine/tests/it/collab_parity.rs` (insert/delete rows and columns between the room's document and the app's command path). Socket scale: `big_workbook.rs` compares all 260 016 cells and 70 002 formula texts, with LibreOffice as the third reader (`CRAFT_XLSX_OPEN=1`). STATUS §142, §104, §93, §90. |
| :114 | Reconnect works | `conformance.rs::a_reconnecting_replica_applies_only_the_missed_sets`, `a_reconnect_stops_at_a_version_gap`, `a_snapshot_and_its_tail_reach_the_same_document`, `a_reconnect_keeps_the_replicas_own_history`; `crates/collab-server/tests/it/rooms.rs::a_reconnect_resumes_the_room_and_its_tail`; `persistence.rs::a_room_survives_a_restart_with_its_counter_and_tail`, `a_compacted_room_reopens_on_its_snapshot_and_retained_tail`. Offline edits are re-based and sent after the relay tail (`LiveRoom::reconnect`/`rebase_local`, STATUS §87); a lost link shows `Notice::Lost`, a reconnect `Notice::Back` (`collab_presence.rs::a_link_notice_survives_ticks_and_the_user_can_dismiss_it`, STATUS §89). |
| :115 | Undo/redo is per user | `conformance.rs::undo_reverses_only_the_actors_own_step`, `redo_puts_the_step_back_on_every_replica`, `per_user_history_undoes_only_the_requesting_users_step`, `undo_refuses_a_cell_a_peer_changed_since`, `undo_survives_a_recalculated_formula_result`, `a_structural_undo_is_refused_after_a_peer_write`. `History::mark_touched` keeps a peer's set linear (STATUS §92); a reconnect keeps the client's own history (STATUS §87, §56). |
| :116 | A viewer cannot edit | `conformance.rs::a_viewer_is_refused_locally_and_still_receives`, `a_viewer_has_presence_but_the_relay_refuses_its_write`, `the_relay_takes_the_author_from_the_session_not_the_change_set`, `a_revoked_peer_loses_its_write_and_its_presence`; `crates/ui-egui/tests/it/collab_presence.rs::a_viewer_sees_the_frames_but_cannot_write` (the `refuse_viewer_edit` gate on every document-changing command); `crates/collab-server/tests/it/rooms.rs::a_viewer_in_one_room_holds_no_role_in_the_other`. Revocation ends the admission in the transport (STATUS §83). Browser room: a page with a view token joins read-only (`collab.inspect` reports `access: "view"`, `canEdit: false`), its `cell.set` is refused by `collab::refuse_viewer_edit`, and D1 stays empty on the editor page (`room_acceptance`). STATUS §141. |
| :117–118 | Commit writes a new version and the original stays; the room's `.xlsx` opens in Excel/LibreOffice | `conformance.rs::a_commit_round_trips_values_formulas_merges_and_sheet_keys` (commit carries the version and sheet keys; a joiner opens it), `a_commit_keeps_styles_tables_charts_pivots_and_print_settings`, `one_cell_change_set_is_not_the_workbook`; `crates/collab-adapter/tests/xlsx_open.rs::the_rooms_commit_opens_in_a_third_party_application` (`CRAFT_XLSX_OPEN=1`); `persistence.rs::a_room_survives_a_restart_with_its_counter_and_tail`. Measured on TASK §8: a 10 000-row, three-sheet room commits 2.04 MiB and LibreOffice reads all 260 016 cells and 70 002 formula texts (STATUS §75, §90). The cabinet's version creation is external integration: this repo produces the `.xlsx` and the versioned snapshot. Browser room: Save As downloads the room replica's commit (`Replica::commit` through `Services::download`) and the bytes carry the formula and `hello` (`room_acceptance`). STATUS §141. |
| :119 | Single-user mode is intact; the feature is behind a flag | `apps/gridcraft/Cargo.toml`: `default = []`, `collab = ["dep:gridcraft-collab-adapter", "dep:gridcraft-collab-server", "dep:craft-live", "gridcraft-ui-egui/collab"]`; `crates/ui-egui/Cargo.toml`: `collab = []`. Without the feature there is no room, panel or gate (`crates/ui-egui/src/collab.rs` module note). The gate runs the single-user suites: 10/10 steps, 6 676 tests, 0 failed, 5 skipped (STATUS §143). `collab_parity.rs` compares the collab document against the plain app command path. The web app has the same optional feature: `apps/gridcraft-web/Cargo.toml` `collab = ["dep:gridcraft-collab-adapter", "dep:gridcraft-collab-server", "dep:craft-live", "gridcraft-ui-egui/collab"]`, `default = []`; without it the bundle has no room. STATUS §141. |
| :120 | RFC, protocol, tests and documentation | `docs/collab/adapters.md` (adapter plan and the per-increment record), `docs/collab/STATUS.md` (109 dated sections), this page; RFC-0020 in `storytold/craft-contrib` (accepted 2026-11-13), ADR-0016 (pin exception), ADR-0021 (adapter source and autonomy); `conformance.rs` (75 cases), `crates/collab-server/tests/it` (55 cases), the UI cases behind `collab` (`collab_presence.rs`, `collab_join.rs`). STATUS §104, §143. Browser room: `crates/collab-server/src/main.rs` (`gridcraft-relay` binary: `--listen`/`--secret`/`--room`/`--store`, `token` subcommand), `apps/gridcraft-web/src/room.rs` (async WebSocket client on the shared adapter), the headless Chromium acceptance script; STATUS §141. |
| :121 | PR in `storytold/gridcraft` | The list used to name `#3613`; it is closed unmerged (head `adb96885`), kept as adapter source. The live artifacts are `storytold/gridcraft#5230` — first adapter slice, head `c67cb589`, 10 files, `mergeable=true` — and `storytold/gridcraft#5216` — the shared agents block synced from canon, head `a2cd8d78`, `mergeable=true` (API, 2026-12-22). The truth line is `fork:collab/integration` at `a44b22c50`; the PRs are the "one click" artifacts, not the line. STATUS §104, §143. |

## What this map does not cover

- **The browser room is opt-in at build time.** `apps/gridcraft-web` carries the `collab` feature
  and a `?room=<id>&relay=<ws-url>&token=<jwt>` (or `&invite=<key>`) surface, with `src/room.rs`
  joining, pumping, feeding, publishing presence and committing on Save; `collab.inspect` reports
  it on the control channel. The participant panel, viewer gate and join surface are still shared
  with `crates/ui-egui/src/collab.rs`, and the native shell remains `apps/gridcraft/src/live.rs`.
- **The browser acceptance is a script run, not a cargo gate step.** `room_acceptance.sh` needs
  `trunk build --features collab`, `google-chrome` and `node >= 22` on the host, so `cargo xtask
  ci` only checks the wasm build; the headless Chromium run on `agents` (2026-12-21) passed the
  three-page scenario (two editors, one viewer, Save As commit) and is recorded in STATUS §141.
- **The cabinet half of §6** — creating a version in the cabinet, the `409` / "save a copy" answer
  to an external file change — is cabinet integration, not in this repository.
- **The feature is off by default.** The native app enables it with `--features collab` (env
  room config); the web build with `--features collab` and the URL query; a plain build has no
  room.
- **A commit's `.xlsx` alone does not carry formula caches** (the reader drops them and
  recalculates on open). The adapter's [`Commit`](../crates/collab-adapter) envelope carries the
  volatile cells' caches (and spills) beside the bytes (`STATUS` §142); a cabinet that keeps only
  the bytes falls back to a deterministic per-version stamp, not the room's volatile values.

## Re-running the evidence

```bash
cargo test -p gridcraft-collab-adapter --test conformance
CRAFT_BIG_WORKBOOK=1 cargo test -p gridcraft-collab-server --test it big_workbook
CRAFT_BIG_WORKBOOK=1 CRAFT_XLSX_OPEN=1 cargo test -p gridcraft-collab-adapter \
  --test big_workbook --test xlsx_open
cargo test -p gridcraft-ui-egui --features collab --test it collab_
# Browser room (headless Chromium over CDP, three pages of one ?room=; see the script header)
apps/gridcraft-web/tests/room_acceptance.sh
```

The big-book runs need `CRAFT_BIG_WORKBOOK=1`; the LibreOffice check also needs `CRAFT_XLSX_OPEN=1`
and a host with `soffice`.
