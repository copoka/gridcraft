# Acceptance — TASK.md's list mapped to evidence

`TASK.md`'s acceptance list (lines 109–121) was last marked on 2026-11-08 against the closed
`feature/realtime-collaboration` branch (`storytold/gridcraft#3613`, closed unmerged as the
adapter source under ADR-0021 §3). This page is the evidence map for the line that holds the work
now: `fork:collab/integration`, head `be62f7de`. It is documentation only — no code, test, pin
(`craft-live`/`craft-crdt` `83724dbd`) or `.github` change travels with it.

How to read a row: the evidence names the case (test function) and its file, the measurement where
one exists, and the dated `STATUS.md` section that recorded the increment. Every case is a real
Rust test over the real command surface and/or the real relay; none of them is a browser run (see
"What this map does not cover").

| TASK.md | Criterion | Evidence |
|---|---|---|
| :109 | Two or more clients edit one workbook at once | `crates/collab-adapter/tests/conformance.rs`: `three_clients_edit_different_cells_and_converge`, `three_clients_insert_and_delete_table_lines_and_converge`, `three_clients_move_sheets_and_keep_a_table_and_its_references`, `two_clients_write_through_one_relay_sequence`. Socket room: `crates/collab-server/tests/it/big_workbook.rs::the_ten_thousand_row_workbook_lives_in_a_socket_room` (two editors over one listener, `CRAFT_BIG_WORKBOOK=1`). STATUS §104, §90. |
| :110 | Cursors, selections and participants are visible | `crates/ui-egui/tests/it/collab_presence.rs`: `a_peer_frame_sits_on_their_cell`, `another_sheet_shows_no_frame`, `a_peer_that_leaves_takes_the_frame_with_them`, `the_panel_lists_the_rooms_peers_with_their_roles_and_colours`, `the_status_bar_names_the_live_room_or_the_reconnect`, `a_down_link_keeps_the_last_known_room_marked_stale`. Presence travel: `conformance.rs::presence_is_latest_wins_per_peer_and_kind`, `presence_never_touches_the_document_or_its_version`, `a_joining_peer_receives_the_presence_of_the_others`. STATUS §82 (sheet frames and colour), §89 (panel and stale notice). |
| :111 | Formulas and values agree on every replica | `conformance.rs::two_replicas_converge_on_cells_and_formulas`, `a_warm_content_set_recalculates_its_own_group_and_the_commit_agrees`, `a_structural_set_follows_the_graph_and_the_commit_agrees`; `crates/engine/tests/it/collab_parity.rs` (insert/delete rows and columns between the room's document and the app's command path). Socket scale: `big_workbook.rs` compares all 260 016 cells and 70 002 formula texts, with LibreOffice as the third reader (`CRAFT_XLSX_OPEN=1`). STATUS §104, §93, §90. |
| :112 | Reconnect works | `conformance.rs::a_reconnecting_replica_applies_only_the_missed_sets`, `a_reconnect_stops_at_a_version_gap`, `a_snapshot_and_its_tail_reach_the_same_document`, `a_reconnect_keeps_the_replicas_own_history`; `crates/collab-server/tests/it/rooms.rs::a_reconnect_resumes_the_room_and_its_tail`; `persistence.rs::a_room_survives_a_restart_with_its_counter_and_tail`, `a_compacted_room_reopens_on_its_snapshot_and_retained_tail`. Offline edits are re-based and sent after the relay tail (`LiveRoom::reconnect`/`rebase_local`, STATUS §87); a lost link shows `Notice::Lost`, a reconnect `Notice::Back` (`collab_presence.rs::a_link_notice_survives_ticks_and_the_user_can_dismiss_it`, STATUS §89). |
| :113 | Undo/redo is per user | `conformance.rs::undo_reverses_only_the_actors_own_step`, `redo_puts_the_step_back_on_every_replica`, `per_user_history_undoes_only_the_requesting_users_step`, `undo_refuses_a_cell_a_peer_changed_since`, `undo_survives_a_recalculated_formula_result`, `a_structural_undo_is_refused_after_a_peer_write`. `History::mark_touched` keeps a peer's set linear (STATUS §92); a reconnect keeps the client's own history (STATUS §87, §56). |
| :114 | A viewer cannot edit | `conformance.rs::a_viewer_is_refused_locally_and_still_receives`, `a_viewer_has_presence_but_the_relay_refuses_its_write`, `the_relay_takes_the_author_from_the_session_not_the_change_set`, `a_revoked_peer_loses_its_write_and_its_presence`; `crates/ui-egui/tests/it/collab_presence.rs::a_viewer_sees_the_frames_but_cannot_write` (the `refuse_viewer_edit` gate on every document-changing command); `crates/collab-server/tests/it/rooms.rs::a_viewer_in_one_room_holds_no_role_in_the_other`. Revocation ends the admission in the transport (STATUS §83). |
| :115–116 | Commit writes a new version and the original stays; the room's `.xlsx` opens in Excel/LibreOffice | `conformance.rs::a_commit_round_trips_values_formulas_merges_and_sheet_keys` (commit carries the version and sheet keys; a joiner opens it), `a_commit_keeps_styles_tables_charts_pivots_and_print_settings`, `one_cell_change_set_is_not_the_workbook`; `crates/collab-adapter/tests/xlsx_open.rs::the_rooms_commit_opens_in_a_third_party_application` (`CRAFT_XLSX_OPEN=1`); `persistence.rs::a_room_survives_a_restart_with_its_counter_and_tail`. Measured on TASK §8: a 10 000-row, three-sheet room commits 2.04 MiB and LibreOffice reads all 260 016 cells and 70 002 formula texts (STATUS §75, §90). The cabinet's version creation is external integration: this repo produces the `.xlsx` and the versioned snapshot. |
| :117 | Single-user mode is intact; the feature is behind a flag | `apps/gridcraft/Cargo.toml`: `default = []`, `collab = ["dep:gridcraft-collab-adapter", "dep:gridcraft-collab-server", "dep:craft-live", "gridcraft-ui-egui/collab"]`; `crates/ui-egui/Cargo.toml`: `collab = []`. Without the feature there is no room, panel or gate (`crates/ui-egui/src/collab.rs` module note). The gate runs the single-user suites: 5 876 tests, 0 failed (STATUS §107). `collab_parity.rs` compares the collab document against the plain app command path. |
| :118 | RFC, protocol, tests and documentation | `docs/collab/adapters.md` (adapter plan and the per-increment record), `docs/collab/STATUS.md` (107 dated sections), this page; RFC-0020 in `storytold/craft-contrib` (accepted 2026-11-13), ADR-0016 (pin exception), ADR-0021 (adapter source and autonomy); `conformance.rs` (74 cases), `crates/collab-server/tests/it` (54 cases), the UI cases behind `collab` (`collab_presence.rs`, `collab_join.rs`). STATUS §104. |
| :119–121 | PR in `storytold/gridcraft` | The list used to name `#3613`; it is closed unmerged (head `adb96885`), kept as adapter source. The live artifacts are `storytold/gridcraft#5230` — first adapter slice, head `c67cb589`, 10 files, `mergeable=true` — and `storytold/gridcraft#5216` — the shared agents block synced from canon, head `a2cd8d78`, `mergeable=true` (API, 2026-12-14). The truth line is `fork:collab/integration` at `be62f7de`; the PRs are the "one click" artifacts, not the line. STATUS §104–§107. |

## What this map does not cover

- **No browser client in the table.** `apps/gridcraft-web` has neither the `collab` feature nor a
  room. The UI half is `crates/ui-egui/src/collab.rs`; the shell and relay halves are
  `apps/gridcraft/src/live.rs` and `crates/collab-server`. Nothing above claims a browser client.
- **No Chromium/Playwright run covers a §3 (presence and UX) or §8 (tests) criterion.** The
  presence frames, participant panel, viewer gate, join surface and notices are exercised by
  headless egui harnesses (`crates/ui-egui/tests/it/collab_presence.rs`, `collab_join.rs`), and the
  convergence, reconnect and large-book cases by Rust relay/socket tests. The browser build's only
  coverage is the wasm gate step; the drop-in page is untested for collaboration.
- **The cabinet half of §6** — creating a version in the cabinet, the `409` / "save a copy" answer
  to an external file change — is cabinet integration, not in this repository.
- **The feature is off by default and the web build ships no toggle.**
- **Volatile formulas** (`NOW`, `RAND`) evaluate per replica until their results travel in an
  ordered set (`adapters.md`, §1); the convergence claims exclude them.

## Re-running the evidence

```bash
cargo test -p gridcraft-collab-adapter --test conformance
CRAFT_BIG_WORKBOOK=1 cargo test -p gridcraft-collab-server --test it big_workbook
CRAFT_BIG_WORKBOOK=1 CRAFT_XLSX_OPEN=1 cargo test -p gridcraft-collab-adapter \
  --test big_workbook --test xlsx_open
cargo test -p gridcraft-ui-egui --features collab --test it collab_
```

The big-book runs need `CRAFT_BIG_WORKBOOK=1`; the LibreOffice check also needs `CRAFT_XLSX_OPEN=1`
and a host with `soffice`.
