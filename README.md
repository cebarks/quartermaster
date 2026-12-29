# Quartermaster (`quma`)

A CLI and web dashboard for managing server-side mods on an [SPT (Single Player Tushonka)](https://sp-mod.com)/[Fika](https://github.com/project-fika) dedicated server. Installs, updates, and removes mods from [SPT Forge](https://sp-mod.com), with a web UI for server hosts and connected players.

Built for Linux hosts running SPT in a Podman container.

## SPT Compatibility

The SPT server image includes .NET and ASP.NET Core 9 and 10 for legacy servers and [SPT 4.1.6](https://github.com/SP-Tushonka/build/releases/tag/4.1.6).
Setup discovers the latest available release from `SP-Tushonka/build` rather than pinning a specific version.
SPT 4.1.6 requires EFT **0.16.9.5.40743** for game and headless clients.

SPT 4.1.6 supports most **4.1.x mods**, not **4.0.x mods**. Its release notes promise profile compatibility
with **4.1.x and newer**, not 4.0.x. Check Fika and all other mods against the target SPT version before
upgrading. Back up the installation and follow the upstream upgrade instructions; updating server files
alone does not update game clients. With the current SPT Launcher, configure the remote
server address manually: the bootstrap scripts' automatic launcher-config edit targets the legacy
launcher format.

New installations preserve upstream's `SPT_Runtime/` server directory. Quartermaster also supports
legacy `SPT/` server directories; this is separate from its flat versus nested data-directory layout.
In-place updates that switch between these runtime directories are rejected before the server is
stopped or files are overwritten. Use a clean target installation and explicitly migrate compatible
mods/profiles instead. Installations containing valid server markers in both directories are rejected
as ambiguous.

Server communication requires the current **launcher v2 HTTP API** (`/launcher/v2/`); the
old launcher HTTP endpoints are not supported. Legacy directory management does not imply
legacy HTTP API support. Container health probes use HTTPS and verify SPT's generated
certificate. Launcher v2 profile registration is username/edition-based; Quartermaster
accounts retain their separate password authentication.

Release extraction and client exports use directory-scoped I/O. Unsafe archive/ZIP names
and links escaping their permitted root are rejected or omitted. Existing relative or
absolute symlinks confined to that root are preserved, including links to missing targets
created during release extraction. Archive-provided symlink entries remain rejected.
Strict client exports also omit client-named links targeting either server-runtime tree;
confined client-to-client links remain supported. Bundle exports are discovered separately
and constrained to their bundle directory. Server/client classification assumes runtime
directory names and aliases stay stable during export; it is not an atomic filesystem
snapshot against hostile concurrent renames or retargeting. Capability confinement still
prevents outside-installation reads independently of that classification prerequisite.

## Features

- **Mod management** — Install, update, and remove mods and addons by name, slug, or Forge ID with automatic dependency resolution
- **Web dashboard** — Real-time server status, mod browsing, task progress via SSE, log streaming
- **Change queue** — Mod operations queue while the server is running, then apply on restart
- **Health checks** — Server liveness, version verification, mod load checks, file integrity (SHA256)
- **Multi-user auth** — Invite-based registration, admin/player roles, session cookies
- **Fika support** — Dedicated headless client management, scaling, and Fika settings configuration
- **HTTPS/WSS proxy** — Transparent reverse proxy to SPT server so clients connect through Quartermaster
- **Convoy mod distribution** — Built-in mod distribution system for syncing mods to connected clients (replaces NarcoNet/modsync). See [client roots, ownership and coordinated upgrade requirements](docs/convoy-client-files.md).
- **Player profiles** — View player profiles with quest, trader, and hideout progress, plus stash viewer
- **Raid statistics** — Per-raid stats tracking via proxy interception, with leaderboard
- **Server Value Modifier (SVM)** — Manage presets in **Admin → SVM Config**. A preset is not selected automatically; create or import one, then activate it explicitly. For overlay-based installations, changes require the SPT runtime overlay to be mounted; restart SPT to apply them.
- **Settings management** — View and manage Quartermaster configuration from the web UI
- **Mod requests** — Players can request mods; admins review and approve with a voting system
- **Mod enable/disable** — Stage explicit enable/disable desires without uninstalling; reviewed Apply changes live state
- **Backup/restore** — Per-mod and full snapshots of mod files, profiles, and config with CLI and web UI support
- **Join page** — Convoy-only client bootstrap scripts for existing matching SPT/BepInEx installations; launch SPT, approve in-game mod sync, and restart if requested (see [Player Client Bootstrap](USAGE.md#player-client-bootstrap))
- **Give Items** — Admin tool to send items to players via the Fika API
- **Fika settings** — Edit Fika server configuration (fika.jsonc) from the web UI
- **Mod config management** — Git-backed config history with diff viewer
- **Notes** — Shared admin/player notes with pinning and visibility controls
- **Reindex** — Rebuild file tracking from Forge archives when tracking gets out of sync
- **RBAC** — Role-based access control with admin and player roles
- **Container lifecycle** — Start, stop, restart the SPT server container via Podman
- **Systemd integration** — Generate and install a systemd service for the web UI

## Quick Start

```bash
# Build
cargo build --release

# Initialize your data directory ("quma init" is an alias for "quma setup")
quma setup --quma-dir /path/to/spt-server

# Start the web UI using the same data directory
quma --quma-dir /path/to/spt-server serve
```

## CLI Reference

```
quma [OPTIONS] <COMMAND>

Commands:
  setup       Bootstrap or initialize Quartermaster for an SPT server (alias: init)
  install     Install a mod and its dependencies
  update      Update installed mods
  remove      Remove an installed mod
  list        List installed mods
  check       Check all installed mods for updates
  reindex     Rebuild file tracking index by re-downloading archives from Forge
  status      Run health checks against SPT server and mod integrity
  server      Manage the SPT server container
  headless    Manage Fika headless clients
  serve       Start the Quartermaster web UI
  generate    Generate configuration files
  invite      Generate an invite code for a player
  backup      Backup mods, profiles, and config
  restore     Restore from a backup
  spt         Manage the SPT server installation (version, check, update)
  apply       Apply queued mod operations
  migrate     Migrate from legacy directory layout to new layout

Options:
  --quma-dir <QUMA_DIR>      Explicit Quartermaster data directory
  --config <CONFIG>          Config file path override
  -v, --verbose              Increase verbosity (-v debug, -vv trace)
  --log-level <LOG_LEVEL>    Set log level (trace, debug, info, warn, error)
  --log-format <LOG_FORMAT>  Console log format (compact, full, json)
  -V, --version              Print version
```

Mods can be referenced by name, Forge slug, or numeric Forge ID. `--force` bypasses queue admission, but never authorizes updating beneath an active server or mounted runtime.

### Safe server-runtime updates

Updates (including update-triggered dependencies and queued updates) share installation-scoped ownership with CLI/web Start, Stop, and Restart. A competing operation fails fast with a busy error; retry after the current operation finishes. Slow dependency downloads can extend this busy window. Different installations remain independent.

For a managed server, Quartermaster inspects the container again before applying an update. It refuses running or unknown states. A stopped container can still have a mounted runtime: Quartermaster automatically unmounts it before any update backup, pending marker, dependency installation, or file replacement, and leaves it unmounted until the next Start/Restart. Required unmount failure stops the operation; it does not continue to drain the queue or start the server.

`quma server recreate` creates a stopped replacement before any configured automatic queue drain. Failed creation or runtime preparation preserves pending operations and their archives; recreation does not start the replacement.

Without a managed container, a failed HTTP ping does **not** authorize automatic unmount. Mounted-runtime updates are refused: stop the server and explicitly unmount its runtime first. Already-unmounted and flat legacy installations retain best-effort HTTP running detection. Quartermaster's lock coordinates its own operations, not external container or mount commands. Successfully installed dependencies are retained if the later parent update fails.

Addon-only legacy disabled-file migration is enabled only during guarded web/serve startup; standalone CLI migration retains its existing disabled-mod prerequisite.

Interrupted-update recovery and necessary legacy disabled-file migration run before auto-start and before the dashboard accepts requests, using the same runtime safety checks and transition ownership. If recovery is busy, container state is active/unknown, or preparation/unmount fails, startup reports the blocker and keeps pending markers and staging for retry. Safely stop the managed server (or stop and explicitly unmount an unmanaged runtime), resolve any inspection/unmount error, then retry `quma serve`. Auto-start never bypasses recovery or a required mount failure. With no pending repair or migration, starting the dashboard does not stop or unmount a running server. Unowned staging directories are left in place because another CLI process may still be downloading; retain recovery evidence and remove abandoned staging only after confirming no process needs it.

### SQLite maintenance and recovery

**Do not roll back to v0.6.0 for a database-corruption incident:** it lacks the SQLite descriptor-lifetime fix shipped in v0.7.0/v0.7.1. The fix prevents that lock-loss mechanism but does not repair existing damage. Quma's full file backup is not a backup of `quartermaster.db`. See [SQLite maintenance, evidence preservation and recovery boundaries](docs/sqlite-recovery.md) before opening a suspect database or restarting services.

### Headless mod exclusions

The behavior below is the default. [Experimental immutable generations](docs/headless-immutable-generations.md) instead share verified read-only mod files between independent client overlays. This opt-in path is for isolated qualification only, not in-place migration. It retains client profile pins across suffix retirement/recreation. Bootstrap recovery is operator-initiated: retrying Create is limited to an untouched pre-dispatch reservation, while an older unsealed Create outcome can be recovered only by supplying and verifying its exact never-started container ID (`--created-id`); a missing ID alone never authorizes another Create. Lost-helper Stop and ordinary Start remain guarded by binding and mount evidence. Configuration editing is stopped-only and refuses uncertain endpoint or mount state. For unmanaged installs, keep external launchers paused until the edit finishes. Publication ambiguity retains staging and evidence for local operator recovery; successful verification seals exactly one proven old/new state and clears the active unresolved marker without moving files. Native host, gameplay, rollback, and test qualification are not claimed complete.

With `[headless] restart_policy = "auto"`, a new Quma session starts existing configured clients once SPT’s loaded-mod endpoint is ready. A successful Quma Stop keeps a client stopped for the rest of that daemon session unless you explicitly start it. Use `manual` to opt out across daemon restarts. This policy does not enable SPT server auto-start or change the container engine’s restart policy.

Mod groups marked `exclude_headless` are reconciled in each managed client's private overlay before its next safe first boot, start, restart or recovery. Saving a group does not interrupt a running client. Player/server payloads and per-client configuration are not removed; re-inclusion uses verified current published files rather than an obsolete quarantined copy.

Cold preparation also copies effective published plugins, patchers, already tracked direct `EscapeFromTarkov_Data/Managed/*.dll` dependencies, and missing configuration defaults into the private client upper, and verifies SPT bundle CRC/size before placing each bundle in its cache. Managed DLLs must have recorded XXH3-128 and size evidence matching the current canonical bytes; vanilla, untracked, and nested-tree DLLs are not exported. Preparation stays additive and preserves existing private config; explicit full overlay/Wine-prefix rebuilds remain destructive. An incomplete inventory or conflicting private file prevents start instead of overwriting user data; retry after resolving the conflict. Both `SPT_Runtime/` and legacy `SPT/` layouts are supported. Running clients are not rewritten on observation ticks; see [headless preparation and exclusions](docs/headless-exclusions.md) for the stopped-client diagnostic.

For an already stopped original managed client, inspect or apply policy offline:

```sh
quma --quma-dir /path/to/quma headless reconcile-exclusions 1 --check
quma --quma-dir /path/to/quma headless reconcile-exclusions 1
```

The command never stops or starts clients, runs migrations, drains queues or performs initial convergence. `--check` creates no policy state, locks, masks or mounts; unsupported running/container/database states refuse. Updating a CLI alone does not update an already-running older daemon. See [headless exclusion reconciliation](docs/headless-exclusions.md) for safety, read-only database and lifecycle contracts.

## Web UI

Start with `quma --quma-dir /path/to/spt-server serve` (default: `https://localhost:9190/quma/login`, listening on `0.0.0.0:9190`). The default self-signed TLS certificate requires a browser exception.

The dashboard provides mod management, server controls, real-time log streaming, player profiles, mod request voting, and admin tools. Players register via invite codes; admins can manage users and approve mod requests. **Approve & stage** requires both `requests.resolve` and `mods.install`: approval, its pinned target, and reviewed queue work are committed together, without installing into the runtime. Preparation failure leaves the decision unchanged. Legacy approved requests offer **Stage install** to install operators. A queue manager reviews and applies the protected batch; requesters see their own awaiting-installation, applying, retry/reconciliation, or fulfilled status without batch details. Unstaging returns linked requests to needs-review; rejection and reopening require `requests.resolve`. Removing a fulfilled mod preserves its history and shows “Previously fulfilled · no longer installed” rather than silently approving it again. Includes a transparent HTTPS/WSS reverse proxy so game clients connect to the SPT server through Quartermaster.

Request details open with a keyboard-operable **Details** button. Decisions update the selected list and tab counts immediately, show the exact resolved target, and retain logical keyboard focus without replacing newer drafts or disclosure choices in surviving rows. The request-create form keeps its selected mod and reason across row and bulk decisions while its CSRF token is refreshed. Preparation failures distinguish unavailable targets, conflicting work, and an installed version that needs an explicit update; every result names its request number, even before a target can be resolved. Reusing queued Forge work verifies the retained archive; a missing or changed archive requires fresh preparation rather than reporting success. Native form submissions remain POSTs if HTMX has not attached. A combined **Unstage & reject** action is offered only for one explicitly identified eligible request and requires both queue-management and request-resolution rights; shared work must be unstaged before deciding each request separately. Independent staged prerequisites and other parents' work survive cancellation. Historical fulfillments with an unknown original version are not presented as a verified match to a later installation.

### Role-aware Workbench destinations

The sidebar and section-local links use capabilities, not role names. A section with one authorized destination still opens that destination; missing integrations do not hide unrelated tools. Existing leaf URLs remain usable.

| Section | Destinations and access |
| --- | --- |
| Workspace | Overview and Mods (Installed, Requests, manager-only Staged Changes). Overview links to permitted unfinished work; it is not another Apply entrypoint. |
| Play | Own profile, raid stats, player setup and notes, retaining private/shared note scope. |
| Server | Runtime status/controls (`server.control`) on Overview; Logs (`server.logs`), Metrics (`server.metrics`), configured Fika Headless and Backups (`settings.manage`). Headless actions retain `headless.manage`; full backup restore also requires `mods.update`. |
| Configuration | Discoverable mod configs and history for signed-in readers; edits/restores require `mods.config.edit`. Installed SVM has a read-only view; editing requires `svm.edit`. Fika settings require Fika plus `settings.manage`; enabled Convoy requires `convoy.manage`. |
| Users & invites | Accounts, roles and invite management (`users.manage`); Give Items is a separate Fika destination requiring `items.give`, not user-management access. |
| Settings | Quartermaster configuration (`settings.manage`), including **logging configuration**, not permission to read the Logs stream. |

For example, a logs-only operator can open `/quma/logs` without access to `/quma/settings`; a give-only operator can open `/quma/give-items` without access to `/quma/admin`. The server enforces permissions on direct requests as well as filtering links. Public join/sign-in, account and game/proxy routes retain their existing behavior.

**Separate management actions:** Backup **Restore** remains explicitly named and confirmed, not a staged mod-library action. Restore takes the same installation exclusion as Apply after confirmation, rechecks stopped state, and refuses while another transition owns the installation or durable unsettled claims/removals/updates remain. Reconcile interrupted work first; Restore is not recovery. A mounted runtime must be explicitly unmounted before Restore. A restore that finishes before Apply and changes a watched target's installed identity or file records invalidates its reviewed queue snapshot; refresh and review again. Convoy **Rehash and republish** accepts current installed bytes into hash/size records and publication, without deploying bytes or changing installed versions. Review the files before using it. Neither action is a substitute for a complete upgrade rollback backup.

Built with HTMX and server-sent events — no JavaScript build step required. The responsive sidebar retains native links at narrow widths. Logs keep hidden-tab disconnection and a bounded entry DOM; reduced-motion preferences remain supported.

## Queue policy migration compatibility

Web mod and add-on install/update controls now **Stage install** or **Stage update**, even when the server is stopped or `queue_changes` is disabled. Staging prepares immutable archives and exact dependency/parent evidence without changing installed files, versions, enabled state or SVM navigation. Bulk results name every attempted root, including failures before version resolution, and independent successful roots can still stage. Compatible duplicates retain their original verified archives; conflicting work is not silently replaced. Install/update permissions authorize staging without granting queue-management access. Queue links and batch details remain restricted to queue managers. Enable/Disable controls likewise stage explicit desired state, including add-ons; repeated submissions do not toggle live state. Removal opens a full named preview before staging. Legacy toggle POST URLs remain available but require `desired=enable` or `desired=disable`; removal POSTs require the displayed preview digest.

Offered update forms retain the displayed eligible target rather than substituting a different compatible version. Changed or unavailable selections require refresh. Bulk results use installed identities, omit current or unsupported sources, and distinguish provider failures from no update. Success feedback includes the selected version and known ID; an exact target installed during preparation is reported as already installed, with no invented pending work. Managers can follow the visible review link after either a native or HTMX result.

Add-on staging resolves the selected add-on `id:version` against the concrete installed SPT version. A missing dependency response group is unresolved, not an empty set. Nested mod prerequisites and already-installed pins are captured alongside the add-on's parent constraint; conflicting parent targets are refused rather than implicitly upgraded. Apply and recovery use only frozen evidence. Migration 032 records prerequisite relationships against the owning add-on, and dependency-changing updates prune only that add-on's set. Shared or independently staged prerequisites survive another root's cancellation.

Migration 027 preserves pending operations, metadata and archive paths while classifying existing entries as `legacy` / `review_required`. Artifact source (`forge`, `url`, or `file`) remains separate from execution policy. New CLI producers explicitly record `cli_automatic`; web producers record `review_required`. Migration 028 distinguishes non-owning outcome history from active claims when a removal reservation exists.

Migration 033 enforces symmetric incoming prerequisite/parent requirements, overlapping graph references across policies, and references held by unresolved execution claims. It preserves existing decisions and artifacts rather than silently repairing legacy conflicts; safe owner retirement remains possible without authorizing new or changed conflicting work.

Direct CLI installs prepare and scan the complete graph before acquiring one installation owner for all mutations and relationship writes. Installed intermediates do not hide missing descendants or protected prerequisites. A changed/protected subject refuses before the first install, and relationship-write errors are surfaced rather than reported as success; this does not add filesystem rollback for a partially failed install. Distinct URL projects still cannot claim an occupied local name, including a name installed earlier in the same reviewed batch.

Before opening an installation with a binary that applies this migration, stop the old daemon, suspend scheduled CLI jobs, and back up the database **and** installation/queued archives. Upgrade every CLI and daemon that accesses that installation together: an old binary cannot honor the new queue policy. To downgrade, stop all writers and restore the matching pre-upgrade database and filesystem backup; do not simply lower SQLite's schema version.

**Reviewed operator path:** `quma --quma-dir /path/to/installation apply` shows protected and automatic work separately, including action, source, installed/target versions, prerequisites and blocked reasons. Interactive application requires an explicit affirmative for the displayed scope and digest, with a configured managed server already stopped. No installation guard is held while waiting for input. Blank input, EOF, decline, nonterminal input (including `yes | quma apply`) and nonterminal output never authorize application; noninteractive use is preview-only for both scopes. There is no `--force`, `--yes` or combined-scope override. A stale or already-used review requires a fresh decision, not an automatic retry.

Queue managers can confirm the same snapshot from the queue panel. Each form carries CSRF, scope and digest; old CSRF-only forms return HTTP 409. Confirming a staged update requires `queue.manage`, not permission to stage new updates. Running, unmanaged, unknown, busy and wholly blocked selections cannot be confirmed. The executor rechecks under installation exclusion and durable SQLite ownership, verifies captured SHA-256/length into private snapshots, and applies pinned Forge mod installs/updates (or completely pinned supported add-ons), plus captured URL installs and GitHub updates, without fresh upstream lookups. Migration 031 identifies new URL installs by canonical project source and name, and URL updates by their existing local DB identity; legacy rows without sufficient identity evidence remain blocked. Successful parent relationships, request publication and queue completion commit together. Fresh Forge mod staging preserves direct per-parent pins, including dependencies already installed; incomplete or conflicting evidence is not an empty graph.

CLI lifecycle/update and web restart consumers use only the shared automatic selection. Supported CLI-origin Forge, add-on and captured URL/file operations keep their automatic policy; protected/legacy work never falls back to automatic execution. Incomplete automatic metadata is not presented as a confirmed dependency graph or used to erase installed relationships. If a failed automatic parent has prior prerequisite evidence but no authoritative pins, its child outcomes remain journaled and the parent stays blocked for explicit unstage/restaging with complete pins. Automatic and direct removals reserve their complete affected mod/add-on subjects before deletion. Protection includes transitive dependents even for target-only choices; conflicts retain work while independent operations may succeed. Protected dashboard removals carry an exact confirmed, dependent-first set of installed mods and add-ons. Preview, staging and reviewed Apply validate identical identities, versions, ownership and dependency edges; drift or cycles require fresh confirmation. A dependent add-on does not authorize removing its unaffected parent. Migration 034 extends pending and claimed references to the frozen lifecycle footprint. Root remove/disable permission authorizes staging; a different queue manager can execute the frozen operation without gaining staging permissions. Automatic/direct paths do not acquire this cascade authority. Unknown legacy work stays visible with an explicit unstage action, not an unsafe immediate-removal recovery shortcut.

Outcome journals retain applied, failed, blocked and uncertain results across manager refreshes. Unresolved claims and removal reservations do not expire or silently retry. Startup with outstanding claim work requires verified managed stop and reconciles frozen target/file evidence without reinstalling; unproven outcomes remain uncertain for operator reconciliation. No-work startup does not inspect, stop or unmount the server. Rejected cancellation does not unlink staged bytes, and cascading row/link edits are atomic. Producers lease fresh archive destinations before exposing them to cleanup and retain those leases through admission, without holding a database write transaction over a download. Startup sweeping skips live producer leases; unreadable supplied archives fail fresh admission rather than becoming apparently successful legacy work. New and reused archive evidence stays bound to the verified inode and hash interval; missing, replaced or changed prepared files reject publication of the staged graph. Mutable originals remain for the ownership-aware orphan sweep. A removal that may have partially executed remains uncertain in its existing reservation journal; it is not replayed or misreported as a pre-execution block, and unrelated removals can still complete.

The mod library defaults to Installed with the table and filters first. Use **Discover & stage** to open the staging form, or **Versions & updates** to jump to runtime versions and available updates. In discovery, choose a result and optionally select an exact version with Tab and Enter or Space. If you don't pin a version, staging uses the latest compatible release. A failed Forge lookup offers a retry and is not reported as no matches or no compatible versions. Native `/quma/mods?tab=installed|requests|staged` links retain filter, sort and group choices; old `#queue`, `#requests` and `#groups` links normalize in the browser. Requests separates **Needs staging**, **Awaiting installation**, and **History**; the selected phase survives reload, and history includes rejected and previously fulfilled requests. Queue managers see installed versions and staged targets, prerequisites and blocked reasons in Staged Changes. Expand **Technical details**, **Review identity**, or **Recent durable outcomes** for provenance, hashes, or execution history. A refused browser confirmation links back to a fresh review; it does not reapply the old selection. Other users retain their own staging feedback without batch visibility. For users who can update mods, Installed rows show update offers separately from installed versions. After a refresh, the row's **Stage update** button stays disabled until a current exact offer is known; unavailable status does not mean the mod is up to date. **Save membership** changes group organization and Convoy distribution only, not deployed payloads, enabled state or staged work. Queue settings describe CLI automatic eligibility; they never make protected web changes automatic.

For a screenshot walkthrough of Overview, Installed, exact-version discovery, Requests, Staged Changes and player views, see the [Dashboard Workbench visual tour](docs/dashboard-workbench.md).

### Upgrade, recovery and rollback checklist

This Workbench upgrade preserves released headless-publication migration 026 and adds queue migrations 027–034. Databases created by an earlier unmerged Workbench build (which used queue migrations 026–033) are not supported upgrade inputs: recreate disposable branch installations rather than opening them with this binary. Keep any such retained installation offline and preserve a matched backup before migrating its data separately.

This branch is unreleased. Its current migration list ends at **033**; migrations 026–033 cover protected queue provenance, outcomes, request links and feedback, source identities, add-on prerequisites and lifecycle footprints. Migration numbers describe this source tree, not a promise that every older binary is compatible. Opening the database with the new binary can migrate it, including from CLI commands such as `status`.

1. **Before any new-binary access**, stop the old daemon and scheduled/manual CLI writers. Stop the managed SPT/headless workloads and resolve mounted runtimes through their supported lifecycle/unmount procedures. Record the old binary version, configuration, container image versions, data layout and database `PRAGMA user_version`; do not change `user_version` manually.
2. **Take and verify an offline matched backup:** database (including any SQLite WAL state), `quartermaster.toml`, installation/runtime and overlay layers, profiles, mod files, private staged/queued archives and their metadata. Include any configured external paths. Use a consistent database backup or copy the complete quiescent database set; copying only the main `.db` while writers exist is not sufficient. Quartermaster's mod/full backup UI is not a complete database-and-queue rollback snapshot. Verify readability, available restore space and SQLite `PRAGMA integrity_check` on the backup; retain the old binary and deployment configuration separately.
3. **Upgrade every CLI and daemon sharing that installation together.** Keep automatic service/container start disabled during validation (for example, `auto_start_server = false` in the installation configuration). Do not run old writers against the migrated database: they do not understand protected queue policy. Check migration/startup output and database integrity, installed versions, role access, request status and retained staged archives before restoring normal service.
4. **Review, do not drain protected work.** Legacy unsourced rows remain review-required. With the configured managed server verified stopped, inspect Staged Changes or run the explicit review command below. Unresolved legacy identities, missing archives or uncertain claims require investigation/reconciliation, not editing rows or deleting journals to force progress. Startup recovery requires verified managed stop when outstanding work needs reconciliation; fix inspection/unmount failures and retry startup without discarding evidence.
5. **Rollback means a matched restore.** Stop all new-binary writers and workloads, preserve the failed-upgrade state separately, and restore the verified pre-upgrade database **and** corresponding filesystem/configuration/queued archives with the matching old binary and deployment versions. Validate integrity, versions, permissions and runtime state before allowing writes. This discards post-backup changes unless separately reconciled. An in-place binary downgrade does **not** reverse schema migrations or recover changed files; lowering `user_version` is not a rollback. Coordinate client-side Convoy compatibility using the [paired upgrade policy](docs/convoy-client-files.md#paired-upgrade-and-rollback).

```sh
# Explicit review, only after upgrade checks and verified managed stop:
quma --quma-dir /path/to/installation apply
# Native dashboard equivalent: Mods → Staged Changes → review and confirm Apply.
# Lifecycle commands are NOT confirmation of protected work:
quma --quma-dir /path/to/installation server restart --drain
# --drain selects eligible automatic work only; protected work stays queued.
```

There is no unattended override for protected Apply. Start/Stop/Restart, startup recovery and ordinary CLI updates must not silently consume protected work. Review digests also bind watched installed-file records: a restore or explicit rehash can require a fresh review even if the displayed version is unchanged. Changes to unrelated installed targets leave that evidence intact.

**Implementation status:** Workbench management and documentation are implemented as unreleased slices, not release certification. Whole-branch independent review and acceptance remain required, including both actual Apply entrypoints against a managed stopped runtime and protected-row survival through real lifecycle actions. Private inspection doubles and passing unit/browser fixtures are not evidence of live Podman/overlay compatibility.

## Database upgrades and legacy hashes

Database schema upgrades run automatically when Quartermaster opens its database. Tracked files now use seed-zero XXH3-128 (32 lowercase hex digits). Legacy SHA-256/XXH3-64 evidence is preserved with algorithm provenance and remains pending/unverified; genuinely unknown NULL baselines remain unknown. Startup does not rebaseline files automatically.

Inspect `quma status --json` (`integrity.unverified_files` includes record IDs, paths and `legacy`/`unknown` reasons), or the file/integrity pages. After backing up the database and installation and reviewing the selected bytes, explicitly trust only the chosen IDs:

```bash
quma --quma-dir /path/to/installation rebaseline --file-id 42 --file-id 43 --trust-current
```

**This action establishes a new integrity baseline from current disk contents.** It does not compare with the old checksum, and never calculates SHA-256 or XXH3-64. The flag is an explicit acknowledgement, not a bulk default. Unselected rows and old evidence are preserved. Disabled mod/addon files are read from the stash; enabled files respect runtime/mod/base overlay visibility.

Missing, unreadable, hidden, unsafe or concurrently changed files stay pending; fix the cause and retry the selected command. Partial success is retained and the command reports failure for unresolved selections. Pending client assets block the entire Convoy v3 generation, not just that mod; pending server-only records remain unverified in health without blocking unrelated publication. After rebaseline, wait for publication or use **Rehash and republish**. See the [paired upgrade and rollback policy](docs/convoy-client-files.md#paired-upgrade-and-rollback) before cutover.

## Configuration

Config lives at `<spt_dir>/quartermaster.toml`. All settings can be overridden with `QUMA_*` environment variables. See [USAGE.md](USAGE.md) for the full configuration reference.

```bash
# Override via environment
QUMA_DIR=~/spt-server quma status
```

## Documentation

- [USAGE.md](USAGE.md) — Full CLI reference, web UI guide, and configuration reference
- [CONTRIBUTING.md](CONTRIBUTING.md) — Development setup, workflow, and code style
- [docs/forge-api-notes.md](docs/forge-api-notes.md) — Undocumented Forge API quirks and behaviors
- [docs/spt-remote-client-connectivity.md](docs/spt-remote-client-connectivity.md) — SPT remote client connectivity investigation and proxy setup
- [docs/headless-exclusions.md](docs/headless-exclusions.md) — Headless mod-group policy, guarded lifecycle preparation and offline reconciliation
- [docs/headless-entrypoint.md](docs/headless-entrypoint.md) — Headless image display isolation, shutdown and native fixture verification

## Development

Requires Rust (2021 edition). `just audit` also requires Python 3 and cargo-audit 0.22.2; see [security audits](CONTRIBUTING.md#security-audits) for setup and the scoped risk acceptance.

```bash
just build      # cargo build
just test       # cargo test
just lint       # fmt + clippy + logging conventions + copy-paste detection
just serve      # cargo run -- serve
just run <ARGS> # cargo run -- <ARGS>
just audit      # dependency audit with tested, version-scoped policy
just changelog  # git-cliff changelog generation
```

**Local dev environment** (bootstraps a real SPT dev environment at `.dev-server/`):

```bash
just dev-init       # bootstrap SPT dev environment via quma setup
just dev-serve      # build & run web UI against .dev-server/
just dev-cli <ARGS> # run any quma command against .dev-server/
just dev-watch      # auto-rebuild & restart on file changes (needs cargo-watch)
just dev-seed       # seed dev database with test data (wipes & repopulates)
just dev-reset-db   # wipe .dev-server/ database (keeps config & structure)
just dev-clean      # remove .dev-server/ and container entirely
just dev-info       # show dev environment settings (port, container, worktree)
```

Dev recipes are worktree-aware — each git worktree gets a unique port and container name for parallel development.

## Architecture

Single Rust binary — the CLI and actix-web server share the same codebase.

| Layer | Purpose |
|-------|---------|
| `src/cli/` | One file per CLI subcommand (clap derive) |
| `src/web/` | actix-web server, HTMX templates (Askama), SSE, HTTPS/WSS proxy |
| `src/db/` | SQLite via rusqlite (WAL mode), RBAC, backup metadata |
| `src/forge/` | HTTP client for SPT Forge API, response cache |
| `src/fika/` | Fika API client, fika.jsonc config, headless session stats |
| `src/spt/` | SPT directory interaction, archive extraction, profiles, game data |
| `src/client/` | Fika headless client supervisor and convergence |
| `src/headless/` | Headless service, guarded private preparation and exclusion reconciliation |
| `src/svm/` | Server Value Modifier browsing and configuration |
| `src/config_mgmt/` | Git-backed mod config history and diffing |
| `src/ops.rs` | Core mod operations (install/update/remove) |
| `src/backup.rs` | Mod backup/restore (per-mod and full snapshots) |
| `src/health.rs` | Health check system |
| `src/queue.rs` | Change queue for deferred mod operations |
| `src/convoy/` | Convoy mod distribution catalog, downloads, and migration |
| `src/container.rs` | Podman container management |
| `src/dirs.rs` | Directory layout resolution (`QumaDirs`) with legacy migration |
| `src/numa.rs` | NUMA-aware container CPU pinning |
| `src/logging/` | Structured logging (console, file, SQLite, SSE broadcast) |
| `src/config.rs` | Config types, TOML serialization, `QUMA_*` env overrides |

## Contributing

Contributions are welcome! See [CONTRIBUTING.md](CONTRIBUTING.md) for development setup, workflow, and code style guidelines.

## AI Disclosure

Portions of this codebase were implemented with the assistance of LLM-based tools (Claude Code, and since 2026 Pi). All architecture, design decisions, and direction were done by a human (Senior Product Security Engineer w/ 10+ years of coding experience), the LLM was used as an implementation aid under continuous human supervision and review.

## License

[AGPL-3.0](LICENSE)
