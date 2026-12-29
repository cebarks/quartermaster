# Headless preparation and exclusion reconciliation

This page describes the default native private-copy backend. The opt-in
`headless.immutable_generations` backend instead shares a verified read-only mod
generation and keeps each client's configuration and Wine state private. See
[Immutable headless generations](headless-immutable-generations.md) for its
commands, prerequisites and outstanding native qualification requirements. A
client with an existing immutable-generation receipt cannot silently fall back to
the private-copy backend when the option is disabled.

## Cold private preparation

Before the first configuration boot and again before the final boot or a stopped
start/restart, Quartermaster reads the effective installation layers and a complete
typed SPT bundle manifest. It verifies published plugin, patcher, tracked canonical
direct `EscapeFromTarkov_Data/Managed/*.dll`, missing default configuration and
bundle bytes, then copies missing entries to the client's private upper using
verified same-filesystem placement. Bundle cache paths include the upstream CRC;
invalid paths, duplicates, missing files or CRC/size mismatches block the start.
The SPT manifest names a mod directory and a relative bundle filename; nested
filenames remain nested in both the source and CRC-scoped cache destination.
Both current `SPT_Runtime/` and legacy `SPT/` server trees are supported; an
installation with both server marker sets is ambiguous and refused.

Managed DLL admission uses the same loaded policy snapshot as the rest of the
inventory. Only direct tracked canonical Managed DLLs are considered: no vanilla,
untracked, or nested-tree traversal occurs. Before inventory admission, each
included DLL must have a recorded canonical XXH3-128 hash, a nonnegative recorded
size, and current effective bytes matching that evidence; excluded entries are not
resurrected by preparation. For selected legacy rebaseline or current-baseline
rehash/republication recovery, see [Explicit server rebaseline](convoy-client-files.md#explicit-server-rebaseline).

Preparation is additive: existing config and unrelated private files are retained.
A differing existing file is a conflict, not an invitation to overwrite it.
Interrupted copies leave no partially published destination; already completed
files can be verified and reused on retry. A receipt records verification, not
permission to delete or replace unowned bytes. The exclusion policy and its
generation/journal ownership are checked before any seed; excluded, hidden,
pending, retired and quarantined entries cannot be resurrected by preparation.
Re-inclusion still belongs to the exclusion reconciler.

Native reconciliation treats successful normal unmount and daemon quiescence as
separate completion conditions. After unmount succeeds, it waits up to five
seconds for the existing process probe to stop observing a FUSE daemon using that
private upper. It does not signal matching processes or use lazy unmount. A
daemon still observed at the deadline or an unexpected process-probe error
refuses and retains the temporary native work for diagnosis; a subsequent operation still refuses active
daemons. This is an observed completion check, not an atomic snapshot against
arbitrary same-account process or namespace changes.

An unchanged stopped client checks bound file identity/size/times and two bounded
content windows (first and last 4 KiB) rather than rehashing every destination;
`--full` hashes every destination byte. Inventory loading still hashes published
sources before an eligible start. Running clients are not mutated
or restarted by observation. A changed publication or invalid evidence requires
fresh verification. An ordinary preparation failure must be diagnosed and
corrected before retrying or starting, not bypassed by deleting journals or
blindly rebuilding the overlay.

A genuinely created private payload also records its creation provenance in the
client's policy journal: the created file's device, inode, size and SHA-256 plus
a file-attached random token (`user.quma.materialization.v1`) are captured from
the actual created descriptor and bound in a nested materializations record.
Tokens are minted only for genuinely new staged objects placed outside admitted
payload paths; first placement uses no-replace publication. Pre-existing equal bytes
remain verification-only: they are never stamped, never adopted when the
publication later changes, and never authorize replacement. Missing, altered or
unrecorded proof refuses preparation and start while leaving the journal,
receipt, tokens and generation byte-identical. On retry, an already-published
created object is reused exactly as recorded. Unpublished exact stages are
durably marked, discarded and replanned against the current publication, never
replayed from obsolete sources. A failed verification-receipt write cannot strand
creation proof in memory, because ownership commits before the receipt is published.

When published plugin or patcher bytes change, preparation can atomically replace
an owned private file only after its original creation proof and full-content
SHA-256 still match. The new file is staged and source-verified before replacement,
receives its own creation token, and commits its ownership before the new receipt.
In-place operator edits remain conflicts even when the old inode and token survive.
Interrupted replacement is conservative: exact new publication can complete
ownership recovery, while an old destination with an unpublished replacement
stage refuses and preserves evidence rather than guessing or replaying it.
A previously verified but unowned plugin or patcher that outlives its publication
also refuses preparation and Start; an operator must restore its publication or
resolve the private leftover. Configuration seeds and bundle caches remain
additive, not synchronized removals.

For failed fresh-client creation, automatic removal is attempted only for the
provably original, never-started container in its created state after its
operation guard, exact ID, name, state and backing are validated; removal uses
that ID without force or volume deletion. Refused or uncertain rollback can
leave state behind, and cancellation does not promise automatic cleanup. Preserve the initiating
error and any rollback diagnostic, inspect the original container and backing
before further action, and never delete an uncertain container or policy
evidence merely to retry.

```sh
quma --quma-dir /path/to/quma headless prepare 1 --check
quma --quma-dir /path/to/quma headless prepare 1 --check --full
quma --quma-dir /path/to/quma headless prepare 1 --full
```

The on-demand `--check` reports pending and conflicting paths for a strictly
identified running or stopped client without creating a lock, receipt or policy
state. Completion is assessed in the client's private upper: a matching file
present only in a shared lower layer can still be reported as pending and must
be copied into the private upper during an authorized stopped preparation. Check
available capacity before applying large pending inventories. The diagnostic
loads and verifies published inventory on request, then rechecks the
container/backing and parsed exclusion journal plus directory-attached generation
proofs before reporting success (including the stopped-client path). Concurrent
semantic journal changes at the final inspection refuse a stale report. Ordinary
unchanged supervisor ticks do not perform this bulk check. Running clients remain
pending until a safe stopped preparation, never restarted by the diagnostic. Applying preparation
without `--check` holds the regular per-client lifecycle guard
and requires strict stopped-container inspection; it does not stop, start or
create a client, drain the queue, or grant creation proof from an empty native
inspection. Resolve conflicts or publication errors before retrying.

With `--check --full`, the JSON report also contains a `publication` diagnosis.
This requires a configured, running Quartermaster-managed `server_container`;
the selected config file and `QUMA_*` overrides select both its inspection and
the SPT endpoint. The diagnostic compares every effective immediate server mod
`bundles.json` (including untracked mods) with two full live bundle responses,
verifies payload bytes, and rechecks server ID/boot, loaded mods, source roots,
namespace and database facts. Matching incomplete responses are not completeness
proof. Missing, masked, malformed, aliased or inconsistent evidence refuses with
a nonzero exit and an unavailable/incomplete diagnosis, without manufacturing
credentials or creating state. Ordinary checks and mutating preparation retain
their existing behavior; this diagnostic does not change actual Start paths.

`publication.complete` and `publication.launch_eligible` are separate: a genuinely
empty publication can be complete, but cannot launch a headless game without
eligible Fika Core and Headless plugins. Configuration defaults are certified
separately from shared payloads and remain private seed-only settings. All
server-required bundles are checked even when the corresponding client plugin
group is excluded. Missing files never constitute proof of an uninstall.

Mod groups marked `exclude_headless` control tracked client files in each managed headless client's private native overlay. Exclusion never deletes shared player/server publications or per-client configuration. Existing private copies are verified and quarantined outside the game view; lower-only payloads are hidden through native copy-on-write overlay operations. Re-inclusion restores verified current published bytes rather than stale quarantined bytes, and unrelated files and unowned masks remain untouched.

## Managed lifecycle

Under `auto` restart policy, the supervisor watches running clients without restarting them. For an existing stopped client, it waits for SPT’s loaded-mod endpoint (ping alone is insufficient), verifies stopped state and prepares the private overlay before Start. The same watcher handles later exits. Waiting for readiness or a busy lifecycle lock does not spend a restart attempt; a failed preparation or Start does. At `max_restart_attempts`, automatic recovery gives up rather than starting without preparation.

Manual Stop is session-local. If a client must stay stopped across daemon restarts, use `manual` restart policy. `QUMA_HEADLESS_RESTART_POLICY` overrides the TOML setting on load and reload. If a service unit supplies the wrong value, editing only TOML will not remove it: correct the unit setting, reload the service manager configuration and start a new daemon in a suitable maintenance window. The separate SPT server auto-start setting is unchanged.

The daemon prepares exclusions before initial configuration boot, subsequent first boot, explicit start/restart, convergence restarts, clean/crash recovery and eligible Ready-memory restarts. It reads a fresh fallible policy at each safe start. A policy, inspection, preparation or namespace failure prevents that start. Saving groups remains non-disruptive: a running client's loaded plugins are not hot-deleted and no restart is scheduled merely by saving policy.

The same per-client operation guard spans stop, stopped-state preparation and actual start. Blocking native reconciliation retains a guard clone even if its outer future is canceled, and cancellation never authorizes a later start. Scale/delete/rebuild acquire the bounded managed namespace in ascending order before destructive work and fail busy rather than bypassing another operation. Existing manual-stop and raid safety checks still apply. A rebuild is destructive to complete client overlays/Wine prefixes; it is not a substitute for exclusion reconciliation.

For native Podman containers whose first inspection has empty `Binds`/`Mounts`, only the actual successful managed creation path can supply opaque, single-use proof binding the exact create request, returned original container ID and durable backing identities. This permits preparation before the first boot; the ordinary existing-container inspector is not relaxed. Supervisor preparation uses the explicitly detected installation context, not a mutable config root or the location of an external config file.

### Overlay generations and destructive lifecycle operations

Active exclusion ownership is bound to the durable overlay root and upper directory identities plus independent directory-attached generation tokens, not to a container ID or a permanently reusable client index. Container-only/NUMA replacement retaining those directories keeps its ownership; ephemeral work-directory reinitialization does not retire it. Authorized rebuild, scale-down cleanup and selected-index deletion retire only the overlays they destroy. Persistent operation-lock inodes, quarantine bytes and private archived journals remain under `headless-policy`, outside the game view.

Before removal, teardown durably archives the journal and records retirement intent under the held operation guard. Unmount, evidence, removal or metadata failures stop the operation without starting replacements. An incomplete retirement blocks ordinary preparation and read-only checks. Retrying authorized teardown, or subsequent guarded convergence, can finish only that already-recorded retirement; a different replacement directory in its place refuses. No missing directory or changed mask alone grants retirement authority. Selected deletion keeps its configured selection available until teardown succeeds, so a failed teardown can be retried.

After successful removal and parent-directory sync, the active journal drops native mask ownership but retains logical path intent and verified historical hashes. Known removed/renamed lower payloads are hidden again in a fresh generation, even when no longer tracked; unknown changed retired payloads still refuse. Current exclusions reapply normally. Re-inclusion uses current verified publications, never quarantine or archived bytes; an unowned mask in the fresh upper is not adopted or removed.

Journal version 3 binds cryptographically random generation labels to the root and upper using the private versioned `user.quma.overlay-generation.v1` extended attribute. Create-only allocation and directory/parent sync precede journal authority and native edits. These labels survive removal of directory children and disappear with their own directory; recycled device/inode numbers alone never authorize deletion. A retry requires the original root proof and, if upper still exists, its original proof. A proven original root with an already-removed upper can finish automatically, as can acknowledgement after the entire root has been removed under durable retirement intent. A replacement root or upper, or missing, malformed or changed proof on a present owned directory, refuses without repairing ownership. Work-directory recreation remains independent.

Version 4 journals additionally carry the nested materializations record. The first genuine creation projects version 4 in memory during whole-set preflight and persists it with the normal intent save; there is no second ownership store and no downgrade path, so readers that do not understand version 4 refuse rather than discard the record. Keep the updated daemon/CLI together once version-4 state exists. Whole-set preflight covers installation destinations, native exclusion destinations, deterministic restoration temporary names, ownership/history paths and policy-state metadata before any publication, envelope upgrade or save, so a conflicting path refuses before mutation. Owned-install batches persist full journal state at intent and completion; native exclusion batches add a cleanup-clear save, with per-action outcomes recorded as small receipt files under a freshly created nonce-bound directory in private policy state. A native result without exact durable proof is unproven: evidence is preserved and the client refuses, never adopting merged absence or replaying obsolete sources.

The backing filesystem must support durable directory user xattrs. Unsupported metadata operations fail closed; there is no inode-only fallback. Interrupted initialization can resume while the journal is still unbound and no native ownership has been granted, retaining valid existing labels and creating only missing labels. Once bound, labels are never silently replaced or regenerated. `--check` only reads proof and never allocates labels, upgrades journals or creates state.

Legacy version-1/version-2 active or pending ownership lacks this durable proof and is conservatively refused, even when numeric directory identities match. Only unbound legacy journals or retired-only logical intent with no active generation, retirement or native mask authority can be accepted by a mutating operation after preflight; old proof is never fabricated. Legacy active/pending installations require separately authorized recovery preserving their data and evidence, not an automatic upgrade, teardown retry or deletion of journals. Unsupported/inconsistent metadata and previously destroyed overlays with stale ownership but **no durable retirement intent** also refuse. Keep the updated daemon/CLI together after version-3 state is written; older readers reject that version. Do not delete policy journals, xattrs or lock files to bypass refusal.

These hooks require the updated daemon. Running the offline command or installing a CLI does not upgrade an already-running older daemon. Private fixture coverage is not evidence of production deployment or successful player raid entry/extraction/save.

## Offline command

```sh
quma --quma-dir /path/to/quma headless reconcile-exclusions 1 --check
quma --quma-dir /path/to/quma headless reconcile-exclusions 1
```

Client indices are positive. The command prints the actual reconciliation report as JSON. `--check` plans changes without creating policy state, locks, directories, masks or mounts. Both modes require inspection of the original managed `fika-headless-N` container; running, paused, restarting, unknown or uninspectable clients refuse with a nonzero exit status. This command never stops, starts, creates, scales or deletes a container. Stop the client using its normal authorized lifecycle before applying. An error must prevent any subsequent start.

The offline path does not load Fika API tokens, profiles, Forge clients or normal configuration, migrate the database, drain queues or run convergence. It requires an existing database and the original native game base/private upper/work binding. Additional/unknown game mounts, changed ownership, aliased paths and mismatching container identities refuse.

## Read-only database contract

The reader never runs SQL writes, migrations or RBAC synchronization. It supports ordinary DELETE-journal databases without a rollback journal, and WAL databases only when both the original WAL and SHM already exist as regular, same-user, non-group/world-writable, single-link files in a non-aliased, same-user, non-group/world-writable directory. Committed WAL data is read through SQLite's normal reader-lock/snapshot protocol, not ignored with `immutable=1`.

SQLite may update existing SHM reader-lock/WAL-index bookkeeping. The promise is **no Quma database/schema/policy/payload writes or source-side sidecar creation**, not byte-for-byte immutability of SQLite's live shared-memory bookkeeping. Missing WAL/SHM, rollback journals, aliases and unsupported namespace states fail closed. This intentionally includes a clean, closed WAL-mode database whose sidecars have been removed; arrange an independently authorized, supported SQLite reader context rather than enabling immutable mode or asking this command to repair it.

The database and installation namespace must remain stable during the operation: no out-of-band rename, unlink, replacement, journal-mode transition, sidecar removal or direct runtime lifecycle action. Ordinary SQLite concurrent writers are supported. Advisory locks coordinate cooperating Quma operations, not hostile writers running as the same Unix account. The held guard detects directory/file replacement and unsafe permission changes before guarded work; it cannot defeat arbitrary concurrent same-account namespace changes.

## Limitations

- The offline adapter does not start clients or install/upgrade daemon hooks. Use the updated daemon for managed lifecycle preparation.
- The offline command refuses a never-started `:O` container with empty `Binds`/`Mounts`: it has no owned creation proof. The normal managed creation path supplies its own trustworthy proof; never boot merely to bypass offline inspection refusal.
- Kernel/FUSE busy detection cannot see every hidden PID/mount namespace. Managed stopped-container inspection is mandatory, not replaced by filesystem checks.
- Global `--quma-dir` is forwarded by the headless dispatch; `QUMA_DIR` and the deprecated `--spt-dir` fallback remain supported.
- Independent implementation review, exact-artifact native validation and separately authorized deployment/gameplay checks remain distinct gates. A successful command is not evidence of player handoff, raid entry, play, extraction or saving.
