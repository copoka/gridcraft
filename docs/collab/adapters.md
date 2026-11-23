# Adapter plan: `#3613`'s code against the RFC-0020 contracts

`#3613` is closed (ADR-0021 §3); the branch `feature/realtime-collaboration` stays in the fork as
the source of the gridcraft adapter. This page says what each module becomes when the contracts in
`storytold/craft-libs` land, so the adapter PR starts from an inventory, not from a rewrite.

## What the branch holds

| module | lines | what it is under RFC-0020 |
|---|---|---|
| `crates/collab` | 3192 | relay-side session: ordered submission, TTL'd scope locks, sequence reconciliation on join, relay-granted replicas, opaque frame passthrough, room key = document id. Becomes the adapter's server half behind the session trait. |
| `apps/gridcraft-collab-server` | 5448 | the relay binary: WebSocket transport, JWT sessions, durable journal, snapshots and compaction. Stays a backend; nothing in the app may name it. |
| `crates/collab-client` | 3743 | client session state: pending queue, resend, recovery by workbook or tail, `Synced` application. Becomes the client half behind the session trait; `Texts` replaces its text path. |
| `crates/collab-web` | 1336 | web adapter (browser transport, classify gate). Follows `craft-web-host`'s session messages (`craft-libs#716`). |
| engine/model/calc hooks | 525 | `take_written`, command boundaries, recalc ordering for remote commands. App-side policy, stays here. |
| `ui-egui` glue | 303 | presence rendering, shared-command entry, viewer read-only. Maps to the shared presence control; the widget comes from the contracts slice, not from us. |
| `docs/collab` | 4248 | protocol and its measurements; the conformance cases below are taken from it. |

## The contract surfaces it must meet

1. **Session.** Ordered submission with opaque scope locks for commands that do not commute, plus
   lock-free `crdt.*` passthrough. Our relay already implements the constraint list (join sequence
   from the persistent counter, relay-granted replicas, opaque frames, document-id rooms); the
   adapter's job is to expose it through the trait, not to keep its own protocol type.
2. **Presence.** Ephemeral latest-wins per peer and kind, allowed without edit permission, never in
   the document. Our current presence is carried in the room protocol; it moves to the trait.
3. **Text.** `Texts` behind the engine; `craft-crdt` only through the differential oracle
   (`craft-libs#345`). `collab-client`'s text path today is the branch's own; it is replaced.
4. **Commit and roles.** Save stays the app's `.xlsx` path; roles are enforced by the backend and by
   the viewer gate in the command entry, as the branch already has it.

## State of the contracts (2026-11-23)

Not merged, so nothing here is pinned: `craft-libs#128` (craft-collab core) is open and dirty,
`#345` (craft-crdt) open and dirty, `#716` (web-host session messages) open; `#160` (cloud
contracts) is closed unmerged, so the earlier "waiting for #160" reading was wrong. House rule 10
forbids a pin on an unmerged revision; ADR-0016 allows a fork pin only with the owner's exception.

## First increment, when `#128` merges

One PR, app side only, no protocol code: an `adapter` module in `crates/collab-client` that speaks
the contract session trait to our relay, keeps the relay behind the trait, and runs the branch's
existing convergence cases (two clients, reconnect, structural-versus-text, viewer refusal) against
an in-process mock. The relay binary then implements the same trait without the app knowing which
is in use. Anything that needs a contract change is an issue on `craft-libs`, not a local fork.
