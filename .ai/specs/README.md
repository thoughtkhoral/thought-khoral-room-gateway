# ThoughtKhoral room gateway specifications

## Current applicability

The released Codex broker and retained room interface are integrated. This
source tree also includes the opt-in Pi fixture-room admission and durable
text-turn APIs. Migration `0008_room_text_turns.sql` defines the task ledger.
[Workspace source and acceptance map](https://github.com/thoughtkhoral/thought-khoral/blob/main/.ai/specs/how/workspace-state.md)

## Controlled room v2

The room gateway supports room v2 negotiation, v1-compatible replay and a
requester-scoped skill roster. Migrations 0009 through 0011 add governed
invocations, leases, terminal receipts and bounded one-hop delegation.
The December 8 packaged rehearsal exercised both projections.
The [implementation How](how/implementation.md) describes the protocol and database boundary.
[Room v2 rehearsal](https://github.com/thoughtkhoral/thought-khoral-platform/blob/595fd84201a0a17b3097884db346a4406386a516/docs/room-v2-rehearsal-2026-12-08.md)

## Pi room text-turn candidate

The broker owns admission, the public transcript snapshot, durable task
reservations and the shared reply. Sixty tests passed against a disposable
migrated database on candidate commit `bbcd411`.

The browser API exposes admission, submission and task view. Only authorized
fixture humans can reserve turns. Internal claims and results require
distinct workload identity and lease binding. The broker excludes targeted
and cross-room entries before handing the transcript to the mediator.
[Broker service](../../src/room_text_turn_service.rs)

## Current workspace state — 2026-11-20

Released-v1.1 defaults consumption is implemented and reviewed at local source `673294e66fed2b6e98d73e08cfe4a23a0e5e4d48`. It preserves both historical vendors and the dependency lock; full isolated-database verification passed 160 tests with one intentional external-agent ignore. This is component-source evidence, not assembled-stack/browser/provider acceptance.

This checkout contains the reviewed released-v1.1 implementation. The
maintainer authorized coordinated integration on 2026-11-23. Frozen component
acceptance commits remain unchanged; packaged/browser/live gates remain open.

- [How: released defaults consumption](how/released-defaults-consumption.md)

See the [root workspace authority](https://github.com/thoughtkhoral/thought-khoral/blob/main/.ai/specs/how/workspace-state.md) for exact source/release
identities, preserved source snapshots and remaining gates. Documentation-only
HEADs are not substitutions for frozen acceptance commits. Earlier dated
checkpoints retain their historical evidence; no runtime suite was rerun for
this prose refresh.

Parent requirements in the ThoughtKhoral root `.ai/specs/` apply here. This project may diverge only through an accepted local decision record that identifies the overridden parent rule and its consequences.

See the [root specification index](https://github.com/thoughtkhoral/thought-khoral/blob/main/.ai/specs/README.md).

For the coordinated Codex conversation status across all projects, see the [shared status guide](https://github.com/thoughtkhoral/thought-khoral/blob/main/docs/codex-conversation-status.md).

<a id="current-verification-boundary--2026-11-19"></a>

## Historical verification boundary — 2026-11-19

The reviewed conversation broker and defaults-discovery implementation is on
GitHub `main`. Its defaults endpoint consumes the unreleased v1.1 candidate
beside the unchanged published v1.0 vendor. The October provider-free broker
and composed synthetic results retain their exact source attribution.

The [owning conversation design](how/codex-room-participation.md) and
[coordinated plan](https://github.com/thoughtkhoral/thought-khoral/blob/main/.ai/specs/how/codex-room-conversations-implementation-plan.md)
are authoritative for implementation and evidence. The later native Linux CI
closes only the worker's tested build/runtime/package-policy gates. It does not
retest this repository or close Task 9 packaged room-stack, rendered-browser,
live-provider, v1.1 publication or production/release acceptance. Earlier dated
checkpoints below preserve the state at their recording time; their local-only,
unmerged and pending-push wording is historical.

## Local areas

- [Approved How: released defaults contract consumption](how/released-defaults-consumption.md) — local v1.1 release transition; historical pins preserved.

- [What: MVP room gateway](what/mvp-room.md)
- [What: public documentation](what/public-documentation.md)
- [How: implementation](how/implementation.md)
- [Decisions](decisions/README.md)
- [Decision 002: ThoughtKhoral project identity](decisions/002-thoughtkhoral-identity.md)

## Facilitator draft-proposal port

The gateway owns the facilitator port, but the legacy `Decision:` prefix
parser is not active. A human uses `/decisions` for governed mutations;
Cognee may occupy the derived-draft port later from
`thought-khoral-memory-engine` and is not a runtime of this project. See root
[decision 005](https://github.com/thoughtkhoral/thought-khoral/blob/main/.ai/specs/decisions/005-room-scoped-poc-memory.md),
[decision 008](https://github.com/thoughtkhoral/thought-khoral/blob/main/.ai/specs/decisions/008-slash-decisions-and-facilitator-boundary.md),
and the [memory-engine POC What](https://github.com/thoughtkhoral/thought-khoral-memory-engine/blob/main/.ai/specs/what/poc-room-scoped-memory.md).

## Room lifecycle compatibility boundary

The workspace UI owns explicit Enter/Leave presentation and closes its client
socket on Leave. The platform owns the non-joining browser bootstrap and
non-secret room URL binding. This gateway and the retained v1 contract remain
unchanged for that lifecycle work: there is no `room.leave` RPC, durable room
membership, kick operation, or history deletion. See the [workspace UI
lifecycle specification](https://github.com/thoughtkhoral/thought-khoral-workspace-ui/blob/main/.ai/specs/what/mvp-ui.md)
and [platform lifecycle specification](https://github.com/thoughtkhoral/thought-khoral-platform/blob/main/.ai/specs/what/local-mvp.md).

## Approved Codex room-participation extension

- [What: codex room participation](what/codex-room-participation.md)
- [How: codex room participation](how/codex-room-participation.md)
- [Coordinated implementation plan](https://github.com/thoughtkhoral/thought-khoral/blob/main/.ai/specs/how/codex-room-conversations-implementation-plan.md)

Approved by the maintainer on 2026-10-05 under [issue 1](https://github.com/thoughtkhoral/thought-khoral-room-gateway/issues/1).
Implementation follows the coordinated plan and its artifact/dependency gates.
Existing runtime behavior is unchanged until the relevant tasks pass verification.

## Task 9 synthetic verification and correction checkpoint — 2026-10-07

Local corrections and synthetic evidence are recorded in the [owning checkpoint](how/codex-room-participation.md). The approved defaults amendment and its correction for UI finding F1 are
accepted on reviewed local synthetic candidate branches. Contract publication, packaged-stack and separately authorized provider/live evidence remain pending. Original runtime is retained; local corrected branches are unmerged.

## Approved defaults-discovery amendment — 2026-10-07

The [approved design](https://github.com/thoughtkhoral/thought-khoral-codex-agent/blob/main/.ai/specs/how/default-settings-discovery-proposal.md) authorizes local defaults discovery and
independent optional controls, with verified unreleased candidate contract pins.
Implementation and synthetic verification follow the amendment plan; publication,
provider use, activation, merge and push retain their separate gates.

## Local main integration checkpoint — 2026-10-07

After explicit user authorization, the reviewed broker candidate at
`2e7d23b467c572819f498c3b9bf14d74a62dc821` was merged into local `main`.
The candidate remains unreleased; publication, provider use, service activation,
and push are still separate gates. Verification is recorded in the owning How.

## Current POC publication checkpoint — 2026-10-07

The reviewed room conversation broker and defaults-discovery integration is
pushed to GitHub `main` at `d70d0e3d99de4bc1bfb3ff74bb8c993457a12f2a`. The
provider-free room/database and catalog checks recorded in the owning How passed.
Packaged-stack and separately authorized live verification remain open; this
experimental POC is not claimed production-ready.
