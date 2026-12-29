# Changelog

All notable changes to Quartermaster will be documented in this file.

## [Unreleased]

### Added

- Add experimental opt-in [immutable headless generations](docs/headless-immutable-generations.md) for isolated nested installations. Stopped clients can share verified mod files while retaining private settings, Wine state and durable profile pins; running clients keep their selected generation. Candidate generations are prefiltered by recorded identity/manifest metadata, then fully verified before launch. Native host, gameplay, rollback and test qualification remain pending.
- Add durable headless source-publication lineage, revision, boot-fence and write-intent records, with startup recovery and local `quma headless verify-publication <write-id>` sealing of restored evidence. Finish pending addon updates on the previous binary before migration 026.
- Certify read-only `quma headless prepare <client> --check --full` diagnostics against independently enumerated effective bundle declarations, two complete live manifests, stable managed-server boot/loaded-mod evidence and a coherent ownership snapshot. Report publication completeness separately from Fika launch eligibility; refuse incomplete or unverifiable evidence without writing client, policy or database state. The default native backend remains available for clients not managed by immutable generations.
- Retain authenticated install-staging identity in publication intents and redact shared web/task diagnostics. Local `quma headless verify-publication <write-id>` refuses unresolved evidence, but seals exactly one fully verified old/new state, advances its revision and clears the active unresolved marker on success; it does not move files or delete the sealed receipt. Headless publication, generation and retirement commands preflight migration 026 and refuse older databases without migrating.
- SQLite maintenance and recovery guidance: unsafe v0.6.0 rollback warning, explicit backup-connection closure, evidence-preserving capture and isolated analysis boundaries. Add a temp-only Python backup-peer lock-loss model with required Linux CI safety checks; this is not a new application fix or database repair.

### Changed

- Make Forge search and exact version choices keyboard-operable. Show whether the install target is pinned or will use the latest compatible release, and keep the pin when filtering versions. Highlight the current Staged Changes sidebar destination and improve Workbench control contrast and Fika compatibility labels.
- Put the installed-mod table before version and update details, with **Discover & stage** opening on demand. Lead Overview with server connection and role-specific review or player activity. Separate request status from mod details and label the legacy **Needs staging** and **History** views. Staged Changes shows decisions and blockers before technical details, with clearer managed-stop messages and higher-contrast status badges.
- Group management destinations into Server, Configuration, Users & invites, and Settings, with capability-filtered local navigation and retained direct URLs. Config readers and single-capability operators retain their destinations; absent Fika, SVM, Convoy and headless configuration do not advertise unavailable integrations. Logging configuration remains separate from the log stream.
- Tailor Overview and Play pages to the signed-in user's capabilities and own progress, preserving local status refreshes, private notes and invite/setup routes. Document coordinated CLI/daemon upgrades, offline recovery and matching database/filesystem rollback; the Workbench remains unreleased pending whole-branch acceptance and live lifecycle/Apply verification.
- Bind reviewed queue digests to watched installed-file records so a same-version backup restore or explicit rehash requires fresh review when those records change. Unrelated installed targets do not invalidate the review. Restore remains a separate confirmed operation; Convoy Rehash changes publication/hash metadata, not installed payloads or versions.
- Organize the mod library around native Installed, Requests and manager-only Staged Changes links, with canonical query tabs, old-fragment normalization and filter/sort/group history. Show installed versions separately from protected staged targets; preserve focused library controls during live row refresh. Group saves edit membership and distribution grouping, never installed or staged state; queue settings explicitly govern CLI automatic eligibility rather than protected web staging. This slice remains pending controller acceptance and independent review.
- Stage explicit web Enable/Disable desires and named mod/add-on removal sets instead of mutating immediately. Removal previews include transitive dependents, owned and dependent add-ons, exact versions and stable dependent-first order; stale or cyclic sets require fresh confirmation. Migration 034 extends existing admission/claim footprints without granting automatic or direct CLI removals dashboard cascade authority. Queue-manager Apply retains verified managed-stop exclusion and never implicitly discovers additional removal targets. This slice remains pending controller acceptance and independent review.
- Make web Forge/URL installs, Forge/GitHub updates, and add-on installs/updates **Stage install** / **Stage update**, independent of runtime and `queue_changes`. Bulk updates report each root's staged, already-staged or failed outcome without oversized cookie feedback. Prepared archives, target/parent evidence and dependency pins are reviewed before a managed-stopped Apply; add-ons resolve their exact version's mod prerequisite forest, including already-installed prerequisites, and migration 032 records those relationships under the owning add-on rather than its base mod; installed files, versions and SVM state do not change during staging. Direct CLI mutations reject protected roots and indirect prerequisites while unrelated subjects retain their existing defaults. Migration 031 adds stable project/name and installed-local subjects for URL work. This producer rollout remains pending controller acceptance and independent review.
- Make request approval **Approve & stage**: privately prepare the pinned target, then atomically admit protected queue work, request links, resolver and history. Identical compatible work can serve multiple requests; fulfillment is tied to each linked target rather than Forge ID alone. Install operators can stage legacy approvals; queue managers can unstage without gaining rejection rights. Request status survives refresh and removal preserves historical fulfillment. Migration 029 links only identifiable legacy request targets; opaque approvals are not automatically staged. This request slice remains pending aggregate acceptance and independent review.
- Record queue origin and review policy separately from artifact source, preserving legacy rows as review-required. Add `quma apply` with separate protected/automatic snapshots, terminal-only affirmative confirmation, and noninteractive preview-only behavior. Manager-only web confirmation binds CSRF, scope and a single-use digest; stale, busy and unconfirmed submissions fail closed. A shared executor claims automatic lifecycle work across processes, verifies private archive bytes and keeps protected/uncertain work queued. Forge staging records authoritative per-parent dependency pins, including already-installed dependencies. Queue outcome journals survive refresh, and startup reconciles interrupted claims only with verified managed stop and frozen file evidence. Removal reservations protect transitive affected subjects, and rejected unstage requests return conflict without deleting claimed bytes. This remains an unreleased workbench slice pending aggregate acceptance and independent review; the library workbench is described in the later slice above.
- Reject HTTP redirects for Fika API calls instead of following them to another endpoint or method.

### Fixed

- Update the HTML sanitization dependency `ammonia` to patched 4.2.8 for RUSTSEC-2026-0716, with a minimum supported dependency version of 4.2.7. Keep existing audit exceptions and informational warnings unchanged.
- Clear a request's selected mod when its Forge search changes without clearing the rationale. Distinguish no matches from a failed lookup, offer a retry, and reject an invalid explicit install pin instead of staging the latest version.
- Keep the selected Requests phase in the URL across reloads and history. A slow stage shows its result and refreshes the chosen phase without discarding the user's newer phase selection or draft. Give vote controls accessible names and keep the sidebar's Log out action current after HTMX request actions.
- Keep exact Installed update offers in sync after filtering or server refresh, without replacing installed versions or reviving an old target. No update action is enabled until a current offer is known.
- Keep late Request HTTP rejections and unconfirmed network results visible without replaying a POST or replacing the selected phase.
- Prepare replacement and original files before mod or full Restore. Reverse handled failures; if interrupted or unable to verify rollback, preserve private recovery files and refuse Apply, Restore and managed starts until the operator reconciles the installation. Explicit Stop remains available; no automatic Restore recovery runs at startup.
- Give a rejected browser Apply confirmation a link back to a fresh staged review and its recorded outcomes, and preserve the success notice after Apply or Unstage. Leave scope, digest, and managed-stop verification unchanged.
- Exclude CLI and web backup Restore from claimed Apply and other installation transitions. Recheck stopped state after confirmation under installation ownership; refuse mounted runtimes and durable unsettled claims, removals or updates before changing files or records, including when the original process lock has been released.
- Initialize Logs after the shared layout helpers and all log panels are ready, so native server/headless deep links do not abort initial loading. Retain hidden-tab stream disconnection and bounded log entries; contain management tables, wrap log controls at narrow widths and respect reduced motion in the signed-in shell.
- Reject superseded installed-library responses before row, sort-field or history changes, including delayed SSE refreshes. Preserve Apply focus only for the same scoped review digest; changed or disappeared confirmation requires deliberate re-review.
- Attribute individual Forge and URL (including GitHub release URL) staging to the authenticated actor, label infrastructure staging buttons, and avoid duplicating protected removal outcomes as automatic reservation results while retaining standalone reservation history.
- Preserve exact dependency-group ownership, installed-intermediate footprints and named add-on parents through staging, Apply and recovery. Migration 033 enforces symmetric prerequisite, parent, review-policy and unresolved-claim exclusions while allowing safe retirement of legacy ownership.
- Bind newly prepared archives to their leased inode through publication, protect complete direct CLI install graphs under one mutation owner, surface relationship-write failures, and recheck URL name occupancy before each install in a reviewed batch.
- Bind offered update forms to server-verified eligible targets and authoritative local identities. Report current sources separately from provider failures, retain actual receipt state and selected version/ID, and keep the visible review link working after an HTMX staging result as well as native submission.
- Keep keyboard focus on the same surviving request control when another row disappears, and initialize replacement drafts/disclosures before HTMX settlement so newer text, selection and open-row choices are never replayed over.
- Verify the archive actually retained by queued Forge-install reuse, binding its digest and inode metadata to the same hash interval. Reject missing, changed or unprepared retained work rather than reporting idempotent success. Release archive locks at the last application owner even when an unrelated inherited descriptor remains open.
- Preserve newer request drafts, disclosure choices and live-control focus across delayed responses; refresh only the retained request-create form's CSRF token after row and bulk POSTs. Label every result with its request number, including failures before target resolution and disappeared requests.
- Preserve standalone and shared prerequisite ownership when unstaging requests; freeze reused row/artifact evidence and reject replaced or uncaptured prerequisites. Queued Forge installs are idempotent only for matching targets/evidence within the same review policy.
- Require full known request targets and every recipient transition at Apply/recovery; retain current decision attribution separately from history and label unpinned historical fulfillment honestly. Combined unstage/reject requires both permissions and exactly the explicitly confirmed eligible request.
- Give request forms safe native POST destinations and full-page fallbacks, named keyboard disclosures with swap focus restoration, immediate tab counts/list membership/target feedback, and per-request bulk results. Migration 030 persists bounded failure categories; exact installed targets no longer require downloading an unused archive.
- Require both request-resolution and mod-install authorization before approving a mod request; rejection and reopening retain their existing resolution permission.
- Preserve uncertain automatic removals in their reservation journal without replay, while retaining earlier successes and continuing independent removals. Migration 028 permits non-owning outcome history without weakening active ownership checks.
- Lease fresh producer archives before exposing them to orphan sweeping, retain ownership through admission, and reject unreadable supplied archives instead of silently admitting uncaptured bytes.
- Repair existing Forge-key dependency records when their installed local endpoint becomes known or changes, keeping reverse-dependency lookups accurate and preserving the edge's identity.
- Refuse managed Start and Restart for an immutable-generation client with a stale NTSync device mapping before stopping the existing process. Native clients retain automatic mapping repair.
- Restore dashboard online-player presence with current Fika responses, which omit profile IDs. Only show per-player messaging when an explicit player identity is available.
- Fix headless raid pre-start requests and handle Fika's task-wrapped responses. Reject malformed, duplicate, or contradictory response fields and HTTP failures instead of reporting success; successful feedback confirms the start was requested, not that the raid finished loading.
- Require headless-management permission for the JSON raid pre-start API while preserving administrative API-token access.
- Keep headless pre-start errors within cookie-session limits so oversized Fika or proxy errors do not break error redirects with a 500.
- Wait for all requested Fika settings before stopping an immutable-generation client’s configuration boot. Recognize both `Use Port Mapping` and the older `Use UPnP` spelling. Missing or duplicate requested settings prevent the playable boot.
- Seed a newly reserved immutable-generation client's private Wine prefix with the legacy-compatible `user.reg` before engine Create. Existing, failed, or replaced prefixes are refused without repair or modification.
- Complete guarded startup import before initial client convergence and generation workers, preventing `quma serve` from exiting on its own startup transition-lock contention.
- Verify pinned headless image content IDs independently of engine display tags, preserve requested access/relabel semantics when qualifying engine-added restrictive bind flags, and journal Create-returned IDs before sealing. Keep bootstrap recovery operator-initiated: `resume-bootstrap` may retry Create only for an untouched `create_pre_dispatch` reservation whose roots, profile, attempt and full Create options still match. For an older unsealed outcome, accept `--created-id` only to seal the exact inspected, matching, never-started `created` container after mount and root proofs; a missing ID never authorizes a new Create, and ambiguous outcomes remain blocked.
- Preserve reviewed dependency edges when queued installs finish, including replay after installation; refuse completion when pinned versions no longer match.
- Fence config, backup, reindex, install, update, disabled-stash and queue operations against incomplete headless source publications instead of silently admitting changed bytes.
- Validate the selected SPT release before stopping or backing up the server, and reuse the staged bytes during the prepared update.
- With headless restart policy `auto`, `quma serve` now starts existing configured clients that are stopped when the daemon starts. Failed automatic starts count toward `max_restart_attempts`; waiting for SPT or a busy lifecycle lock does not.
- Guard B1 Stop when its helper is lost by requiring either verified helper identity or independent proof the mount is absent, while still checking binding roots. Ordinary Start refuses unresolved binding/bootstrap evidence. Retain durable profile pins through suffix retirement and retry the retired suffix through convergence without restarting the preserved prefix or SPT.
- Restrict configuration editing to positively stopped managed installations, or unmanaged layered installations with positive unmounted proof and a refused connection to the configured literal loopback endpoint. Refuse remote endpoints and uncertain state.

## [0.7.1] - 2026-12-08

### Added

- Record genuine creation provenance for privately prepared headless payloads: the policy journal advances to version 4 with a nested materializations record binding each created file's device, inode, size, SHA-256 and a file-attached `user.quma.materialization.v1` token captured from the actual created descriptor. Pre-existing matching bytes stay verification-only and are refused rather than adopted; missing, altered or unrecorded proof refuses preparation and start without repair, replacement or journal writes.
- Recover interrupted private creation after a failed verification-receipt write: durable intent records the exact staged object before publication and ownership commits before the receipt. Retry reuses an already-published created object exactly as recorded; unpublished exact stages are durably marked, discarded and replanned against the current publication, never replayed from obsolete sources.
- Bound private policy persistence: owned installs persist full journal state at intent and completion (two saves per batch, independent of path count) and native exclusion work at intent, completion and cleanup-clear (three saves), with per-action native outcomes in small durable receipt files under a freshly created, nonce-bound policy-state directory. A native result without exact durable proof stays unproven and refuses instead of being adopted from merged absence.

### Changed

- Apply CPU-affinity settings only to each headless client's private upper during guarded creation: overlay setup no longer patches the shared installation `Game.ini`, an already-equal value leaves the file byte-identical, and a symlinked settings path refuses instead of writing through an alias.
- Give mod/addon removal and queued-apply drains server transition authority: immediate removals acquire the existing transition guard with the plain busy refusal, queued drains and prepared web workers forward the already-held guard, and queue insertion, prompts and cancellation stay lease-free.

### Fixed

- Accept the SPT bundle manifest's mod-directory `ModPath` and nested relative `FileName` during headless preparation, while rejecting unsafe paths and destination conflicts before reading bundle payloads.
- Wait for observed FUSE daemon quiescence after native unmount before reporting completion or removing temporary work. A five-second deadline or unexpected process-probe error refuses cleanup and retains work; live-daemon refusal remains enforced for subsequent reconciliation.
- Update the locked `serde_json` dependency to 1.0.157 to address RUSTSEC-2026-0649, RUSTSEC-2026-0650, and RUSTSEC-2026-0659.
- Update genuinely owned private headless plugins and patchers from current published bytes without recreating the client. Replacement requires the old file's exact creation proof and full-content SHA-256; operator edits and verification-only copies remain conflicts. Stage and verify the new file before atomic replacement, committing its new ownership before the verification receipt.
- Refuse stopped-client preparation and Start when a previously verified, unowned plugin or patcher survives removal of its publication; preserve the private file and prior evidence rather than deleting or adopting it.
- Roll back Convoy group imports as one database transaction if any group or membership assignment fails, leaving the import pending for retry.

## [0.7.0] - 2026-12-06

### Breaking

- Replace setup and invite `mods.zip` downloads with `/quma/setup/convoy.zip` and `/quma/join/convoy.zip`. Downloads contain only the enabled installed Convoy build's two tracked DLLs, not the full client mod pack, and fail closed if either DLL is unavailable or unsafe.

### Added

- Log startup verification of SQLite MAIN/SHM locks and the parked validation descriptor count; report missing locks without aborting the service.
- Add `quma headless prepare <client> [--check] [--full]` to inspect or prepare a stopped client's private mod payload and bundle cache.

### Changed

- Document public HTTPS notifier routing and the metadata rewrite settings needed to advertise the correct endpoint.
- Remove automatic full-mod-pack ZIP warmup/rebuilds and the retired `[setup_zip]` filtering settings (old TOML sections are accepted and ignored). Setup no longer offers a manual full-pack download; standalone bootstrap requires matching SPT/BepInEx and installs only the server's Convoy DLLs before in-game synchronization.
- Make Linux and Windows bootstrap scripts Convoy-only installers, including offline ZIPs. Preserve launcher settings and transactional backups; launch SPT afterward, approve Convoy's in-game sync and restart if requested. Script generation refuses unavailable Convoy builds.
- Scope the RUSTSEC-2026-0594 audit exception to registry `cookie` 0.16.2: Quartermaster does not use the fork-without-exec process model required for nonce reuse. Keep the finding visible and other versions, sources, and advisories blocked unless separately excepted.

### Fixed

- Isolate each headless client's X server and bound client shutdown so one client's display lifecycle does not take down its peers.
- Prepare published client plugins, patchers, tracked direct Managed dependencies with recorded canonical XXH3-128/size matches, missing configuration defaults, and verified bundle-cache files before headless configuration or game startup. Additive preparation and fresh-create preserve client configuration, profiles, Wine state, and exclusion ownership; explicit full overlay/Wine-prefix rebuilds remain destructive. Stale, pending, malformed, or mismatched Managed evidence now blocks start instead of seeding unverified DLLs or booting a partial client.
- Accept Podman's omitted pre-boot game-overlay binding only for the exact owned creation request, without relaxing ordinary stopped-client inspection.
- Preserve headless client definitions and non-form settings when saving settings with a blank or absent deprecated install-directory field.
- Prevent read-only database validation from silently releasing SQLite locks and allowing another process to remove a live WAL, which can cause database corruption. Preserve locks on refused opens as well as successful ones.
- Submit exact SPT edition identifiers during invite registration: `Prepare To Escape`, `Edge Of Darkness`, and `Unheard` (#391).
- Drain queued operations during server recreation only after the replacement exists and is verified stopped; preserve queued archives on creation or runtime-preparation failure. Keep addon-only legacy disabled-file migration confined to guarded web/serve startup without expanding standalone CLI migration.
- Recover interrupted mod/addon updates under runtime transition ownership before auto-start or serving requests. Block unsafe recovery visibly while preserving pending markers and staging; guard necessary disabled-file migration, and leave live runtimes alone when no repair is needed. Defer unowned staging cleanup so concurrent downloads are not deleted.
- Coordinate mod/addon updates and their dependencies with server lifecycle and queue application. Safely unmount stopped managed runtimes before updates, leave them unmounted until Start, and refuse mounted unmanaged updates or unsafe/contending operations instead of exposing stale runtime bytes.
- Restore Give Items search with current Fika by fetching the item catalogue from `/fika/api/data` instead of the retired `/fika/api/items` endpoint.
- Reload the mod groups tab after a successful save instead of leaving the Save Groups button stuck on "Saving..." when already on `/quma/mods#groups`.

## [0.6.0] - 2026-11-26

### Breaking

- Require paired Convoy protocol 3 delivery using canonical XXH3-128 identities and lengths. V2 catalog/object routes are retired; legacy receipts are not served. XXH3-128 detects accidental corruption but does not authenticate content or resist intentional collisions.
- Preserve legacy tracked checksum evidence as pending instead of automatically trusting current files. Use selected `quma rebaseline --file-id <id> --trust-current` actions; pending client assets prevent publication. Client legacy ownership needs explicit player review, with separate backed-up DLL replacement consent for differing bytes.

### Changed

- Use XXH3-128 for archive/file tracking, integrity, publisher snapshots, delivery validators and client verification. Retain old store bytes against the configured capacity; insufficient migration space fails without deleting retained data or increasing the limit. See [migration and rollback](docs/convoy-client-files.md#paired-upgrade-and-rollback).

### Fixed

- Detect SVM in the managed server overlay and expose its preset editor. Leave SVM inactive until a preset is explicitly activated; for overlay-based installations, editing requires the mounted SPT runtime.
- Keep pending disabled mod/addon records visible as unverified. Reject conflicting object lengths and non-v3 protocols before restoring publisher receipts.

## [0.5.0] - 2026-11-26

### Upgrade notes

- Upgrade Quartermaster and the standalone [Convoy v0.7.0 client](https://github.com/cebarks/convoy/releases/tag/v0.7.0) together. Legacy Convoy catalog and ZIP delivery return `410 Gone` when enabled; setup and invite ZIPs are unchanged. See [Convoy file policy and rollback](docs/convoy-client-files.md#paired-upgrade-and-rollback).
- The paired file transfer was tested end to end on Linux/Mono. Native Windows/Unity startup, interrupted sync and loaded-DLL replacement still need qualification before rollout.
- Headless exclusion ownership uses journal format 3 and requires durable directory user xattrs. Active or pending format-1/2 ownership cannot be upgraded safely from inode numbers alone and now refuses automatic adoption or teardown; preserve its data/evidence for separately authorized recovery. Keep the updated daemon and CLI paired. See [overlay generation and recovery requirements](docs/headless-exclusions.md#overlay-generations-and-destructive-lifecycle-operations).

### Added

- Add `quma headless reconcile-exclusions <client> [--check]` for offline, stopped-client exclusion reconciliation without migrations, lifecycle controls or startup convergence.

### Fixed

- Publish scoped client files, package-tracked Managed DLLs, and eligible bundles as immutable, resumable Convoy v2 objects. Queue rehash and republish in the background and expose publication status in the Convoy admin tabs.
- Enforce mod-group headless exclusions before managed first boot, start, restart and recovery using guarded private overlays, verified quarantine and current-publication restoration; preserve player/server payloads and per-client configuration.
- Retire generation-bound exclusion ownership during authorized headless overlay destruction so rebuilt/reused indices can prepare safely, preserving retired-path protection, quarantine evidence and persistent operation locks. Durable directory proof prevents recycled inode numbers from authorizing deletion of a replacement overlay while preserving proven partial-removal and restart recovery.
- Clear omitted group memberships when replacing the complete mod-group set so reused group IDs cannot inherit stale assignments.
- Allow `proxy_rewrite_http_host` to advertise the player HTTPS hostname without changing the direct notifier or managed headless addresses.
- Preserve managed headless loopback routing when SPT proxy authentication is disabled, without changing Quartermaster's dashboard or API authentication.
- Link profiles created by the stock SPT launcher's PUT registration as well as legacy POST registration.

## [0.4.1] - 2026-11-23

### Fixed

- Reject Convoy archive requests when Convoy is disabled, even if an archive is cached. The player setup ZIP remains independent of the Convoy setting.

## [0.4.0] - 2026-11-22

### Upgrade notes

- Back up your installation and database before upgrading. SPT 4.1.6 requires EFT **0.16.9.5.40743** on both player and headless clients. Check Fika, mods, and profiles against the target SPT version; the SPT 4.1.6 release notes do not promise compatibility with 4.0.x profiles or mods.
- Quartermaster requires the launcher v2 HTTP API. Legacy `SPT/` runtime directories are still supported, but switching between `SPT/` and `SPT_Runtime/` in place is not. Use a clean target installation and explicitly migrate compatible mods and profiles. Configure the current launcher’s remote server address manually.
- Tracked file checksums now use xxHash3-64. Use a Convoy client that supports it. On first startup, Quartermaster recomputes legacy SHA-256 records from **current file contents**, establishing a new integrity baseline rather than checking against the old digest. Missing or unreadable files stay queued for retry.
- Convoy client archives now read overlay layers, but bundle discovery and forced catalog rehash still read the base tree. Separate Convoy client validation behavior is unchanged.

### Added

- Add a Quartermaster OCI image and purpose-built SPT server image.
- Add a headless management API, container rebuilds, status updates, and controls in the CLI and web UI.
- Add version-specific mod installs, `quma list --tree` for dependencies, and a change queue that resolves dependencies and stages downloads before applying changes.
- Add bundle predownload support and Forge mod GUIDs to Convoy catalogs.
- Check GitHub for Quartermaster releases and send optional Discord notifications for mod updates.
- Add reusable invite codes and a web action to check for mod updates.

### Changed

- Use OverlayFS to keep managed mod and runtime changes separate from the clean SPT base and isolate headless clients. Use `quma migrate --dry-run` to preview moving a flat installation into the separate data layout.
- Use xxHash3-64 instead of SHA-256 for tracked files and Convoy catalog checksums.
- Push status changes to the dashboard using server-sent events instead of polling for them.
- Discover SPT releases from the current `SP-Tushonka/build` upstream and use the successor Forge API at `sp-mod.com`.
- Include .NET and ASP.NET Core 9 and 10 in the SPT server container for legacy servers and SPT 4.1.6.
- Support native `SPT_Runtime/` server paths alongside legacy `SPT/` paths, including mod tracking and server-file filtering.
- Use the current launcher v2 HTTP API for health, version, loaded mods and profile registration; retire legacy HTTP routes. Verify the server certificate in container health probes.
- Normalize runtime/client prefixes after wrapper stripping as well as before classification and extraction.
- Omit client aliases targeting server-runtime files from strict client ZIP exports, while preserving confined client-to-client links.
- Show dependency-preview lookup failures inline instead of reporting an empty dependency tree.
- Reject cross-layout SPT updates before stopping the server or overwriting files.
- Pass the installed SPT version to Forge dependency resolution and parse its current grouped dependency responses.
- Propagate ambiguous runtime-layout errors through path helpers and exclude entire server runtime trees from client exports.
- Confine ordinary mod ZIP reads, bundle manifest reads, bundle hashing/ZIP exports, and release writes to directory capabilities. Reject unsafe archive paths before update side effects, preserve confined existing symlinks, and reject escaping paths/links.
- Update Forge links and support current `/mod/{id}/{slug}` URLs while retaining legacy mod URL input support.
- Document SPT 4.1.x mod/profile compatibility and the required EFT 0.16.9.5.40743 client build.

### Security

- Update Actix HTTP and the transitive URL parser to patch HTTP/1.1 request-handling and URL parsing vulnerabilities without changing the dependency audit policy.
- Upgrade bundled SQLite to a patched release, retaining file-backed WAL persistence and registered migration behavior.
- Patch Markdown parser and HTML sanitizer advisories while retaining tables/strikethrough rendering and keeping wikilinks disabled.
- Update Actix HTTP/file serving and Quinn UDP to patched releases, preserving streamed ZIP ranges and cache validators, HTTP gzip/Brotli, and the existing audit policy without new waivers.
- Disable the optional HTTP zstd codec to remove vulnerable transitive zstd releases, while retaining HTTP gzip/Brotli and patched archive zstd support; add no audit waivers.
- Reject duplicate Authorization headers and conflicting proxy session cookies. Normalize EFT's agreeing, valid redundant session cookies into one canonical header shared by authentication and HTTP/WebSocket forwarding, so validated and forwarded identities cannot diverge.
- Accept Fika Headless's profile-ID Basic credentials only on its exact local WebSocket route, requiring live managed-container identity even for linked player accounts; ordinary API routes remain cookie-authenticated.
- Allow sessionless prestige PNG artwork GETs only for validated 24-hex filenames in the three supported static image paths, without exposing arbitrary files or other methods.
- Authenticate local managed headless sessions against live container identity without disabling player authentication. Reject forwarded peers, stopped/unmanaged containers, and unassigned profile IDs; disabled linked accounts remain blocked.
- Permit only `GET /singleplayer/customEnumEntries` for SPT's pre-session assembly patching, alongside the existing launcher bootstrap routes. Other methods and game/profile routes still require authentication.
- Upgrade TLS, HTTP/2, HTML sanitization, and ZIP dependencies to patched releases. Propagate ZIP entry-name decoding errors during mod detection and extraction while preserving legacy CP437 filenames. Keep one explicit, version-scoped risk acceptance for Actix's unpatched `h2` 0.3.27 HTTP/2 denial-of-service advisory, enforced by the same tested audit gate locally and in CI.

### Fixed

- Apply the missing update-notification and legacy-hash migrations without replaying the existing GUID migration; persist notification deduplication across restarts.
- Rebaseline legacy SHA-256 file records to xxHash3 from current disk contents, preserving current hashes and retaining unavailable files as retryable pending work.
- Serve both Convoy client download endpoints from the installation layers without mounting the overlay. Reject incomplete archives for catalog-advertised client files and ignore ZIP caches from older versions.
- Confine profile restoration to its writable profile directory, rejecting escaping destination aliases without overwriting base/outside targets while retaining confined leaf aliases.
- Normalize relative overlay mount targets and decode mount-table escapes so profile/config writes use the actual mounted view, including installation paths with spaces or backslashes.
- Ignore stale unmounted Fika configuration files; resolve the current installation layers instead.
- Use the shared layered exporter for join bootstrap and setup cache-miss downloads, preserving configured file selection. Treat native zero-size whiteouts as terminal absence without falling back to lower files, while allowing restored nonempty data.
- Read registration profiles and raid-start snapshots from the layered profile union rather than the base only.
- Keep authenticated managed headless clients' advertised HTTP and direct backend addresses on explicit loopback ports, including clients with enabled database account links, so public URL rewriting does not send them back through an external route. Managed direct URLs use the local SPT port, not an external forwarding override.
- Allow up to 180 seconds for first-boot Fika config generation after locale initialization, rather than aborting valid cold starts at 60 seconds.
- Clean up empty, inaccessible internal OverlayFS work directories on rootless retries and teardown without following symlinks; abort teardown before deleting data if unmounting fails.
- Use the live server overlay for Fika configuration changes. Read the visible runtime/mod/base profile union even while unmounted, preserving overrides, whiteouts and opacity so full backups do not omit lower-only profiles; keep profile writes out of the immutable base.
- Fail headless provisioning when generated profiles are unavailable instead of assigning player profiles or launching clients with empty authentication tokens. Validate NUMA recreation assignments before stopping or removing an existing client.
- Mark invitation signup requests as uncompressed JSON so SPT does not try to inflate them as zlib and return an empty registration response.
- Accept `quma init` as an alias for `setup` and document the required `--quma-dir` option for custom installation paths.
- Recognize fresh server archives before mutable `user/mods` directories exist, so setup can be rerun on overlay installations. Preserve the recorded container name on rerun unless `--container-name` or `--dev` overrides it.
- Print the correct TLS-aware login URL and data-directory-specific next steps after setup.
- Read current Fika server configs that no longer contain `launcherListAllProfiles` or `background`, while preserving older configs.
- Build player mod downloads from runtime, mod, and base layers instead of producing empty archives for overlay installations; exports also work while the server overlay is unmounted and respect dangling shadows, whiteouts, and opaque directories.
- Isolate the config-path test from concurrent `QUMA_CONFIG` overrides.
- Use debug-level logging for the hot-path headless CRC diagnostic.
- Launch the Linux server through its managed DLL so freshly extracted files do not need execute permissions.
- Improve headless first-boot cleanup, image pulls, overlay permissions, and P2P endpoint handling.
- Preserve game and mod files when migrating an existing SPT runtime into the nested layout.

## [0.3.1] - 2026-07-08

### Bug Fixes

- *(headless)* Improve entrypoint reliability and log output (#301)([744df64](https://github.com/cebarks/quartermaster/commit/744df64b6786d9c7d09f2c5668193a59058b82e2))
## [0.3.0] - 2026-07-08

### Bug Fixes

- Sweep quick bugs — SVM constant, overlay path, scale-down, hideout name (#228)([423861d](https://github.com/cebarks/quartermaster/commit/423861de1695b17ae567ad2d1987699d223bb7a5))
- Sanitize PHPSESSID and gate dismiss_task (#230)([8c1ad89](https://github.com/cebarks/quartermaster/commit/8c1ad894a5276beaf0e5181e479f2107ccbf9afb))
- Security hardening — permission gaps, DB constraints, password complexity (#231)([c608022](https://github.com/cebarks/quartermaster/commit/c6080221d9991aea4111e0299a8989e8d2d4f6d6))
- Use shared SELinux label for headless wine-prefix mounts (#232)([3348e16](https://github.com/cebarks/quartermaster/commit/3348e1646e3bc55e7b4d3e7c1df4ce5c050d8a07))
- Logging view improvements + headless log tab (#236)([38e551c](https://github.com/cebarks/quartermaster/commit/38e551cb5d4cecf98469145ef0d7e3d5693353fb))
- Security hardening — CSRF rotation, global rate limiting, permission checks (#237)([f87c51f](https://github.com/cebarks/quartermaster/commit/f87c51fed9fd69a1408d61191b0247c3d7ad1a4b))
- Reject headless.install_dir inside spt_dir (#240)([d8547f5](https://github.com/cebarks/quartermaster/commit/d8547f52b729ef9594a78162a05ed58e342d68e1))
- Bootstrap script bugs — path traversal, addon files, bash hardening, empty URL guard (#241)([7181119](https://github.com/cebarks/quartermaster/commit/7181119b019c397437a812522a058d03ce284eb4))
- Prevent infinite hang on large mod downloads (#242)([3b13cb9](https://github.com/cebarks/quartermaster/commit/3b13cb9b5e4761c523b5bd86d2f71594472eb850))
- Top priority bugs — forge links, fika compat, queue deps, SVM upload (#244)([b8e944c](https://github.com/cebarks/quartermaster/commit/b8e944c55771ea62620403c7b7cd2571f83c4c58))
- Accept null serverId in raid start requests (#247)([3e81a31](https://github.com/cebarks/quartermaster/commit/3e81a31ad5c6799ef1d836e6a4dc792a3c2001ec))
- Correct Forge URL path /mod/ (singular) (#250)([a8a4586](https://github.com/cebarks/quartermaster/commit/a8a4586204c0a1ded0d0f288465536b459811681))
- Stop relaying WebSocket Ping/Pong through proxy (#254)([b2f62dd](https://github.com/cebarks/quartermaster/commit/b2f62ddd10ca9e740e66fba97a8e977130ade081))
- Strip UTF-8 BOM from SVM config files (#257)([2412ae9](https://github.com/cebarks/quartermaster/commit/2412ae9ddf8da6d6f10d58ac2a679d1dceea5f4b))
- Use step="any" for SVM float inputs (#259)([1e4081f](https://github.com/cebarks/quartermaster/commit/1e4081f38753f0a1f7821057f2169dc8ea249568))
- Use same-filesystem staging dir for mod installs (#260)([5971780](https://github.com/cebarks/quartermaster/commit/59717802a01983179469ff7b6f2e3067aa330dd5))
- Handle None forge_mod_id in backup, restore, and remove paths([c2d490a](https://github.com/cebarks/quartermaster/commit/c2d490a9f9fcefa04a160d6c7dc00c7072cc03a4))
- Address final review findings([979bae6](https://github.com/cebarks/quartermaster/commit/979bae628bd5a24b0edab5b492d8161827990d63))
- Web queue drain panic on URL installs, deduplicate name derivation([75b2bbc](https://github.com/cebarks/quartermaster/commit/75b2bbcdcf4b0d0708ab9a1cb192358e67a4fb65))
- Correct server file exclusion prefix in setup mods.zip (#262)([6c01d6f](https://github.com/cebarks/quartermaster/commit/6c01d6f1ad1ca8fb1020d9ff0ba0c44740a252d0))
- Set OVERWRITE_FIKA=false on SPT server container (#264)([e9e2f3a](https://github.com/cebarks/quartermaster/commit/e9e2f3a8892ce4c8c9f7bebd5c5f8013376369ed))
- Add missing requestcompressed header to Fika API calls (#268)([07c6d23](https://github.com/cebarks/quartermaster/commit/07c6d23f8368bccbacaa1fc7188afec2b051bf3f))
- Close headless sync gaps in web install and disable/enable (#267)([0ec2e43](https://github.com/cebarks/quartermaster/commit/0ec2e4353798d7c9d4ca6240664152543e9ee55d))
- Restart headless containers when Fika is updated (#269)([37cfd40](https://github.com/cebarks/quartermaster/commit/37cfd40a032747b4a1f8bd0abb30c0277d1204e6))
- Copy Fika.Core from server directory instead of downloading from Forge (#270)([0bdcf40](https://github.com/cebarks/quartermaster/commit/0bdcf40c4c3ae821487d602c177d62c638437297))
- *(convoy)* Suppress dead_code warnings for convoy group types([44144fe](https://github.com/cebarks/quartermaster/commit/44144fe4fb1ba34f001f7eaaf122f307bee78dc5))
- *(convoy)* Use structured logging for catalog cache rebuild error([a607216](https://github.com/cebarks/quartermaster/commit/a607216683b035ae697e49dbd528464616f93dbb))
- *(convoy)* Register migration 012 and fix trigger ordering([1a71cf9](https://github.com/cebarks/quartermaster/commit/1a71cf968ddaa0d8c0d052ebfad1cada4f31879d))
- *(convoy)* Address code review findings — transaction safety, addon invalidation, test cleanup([1de797b](https://github.com/cebarks/quartermaster/commit/1de797bab8178b8ad0e62046c7bc1a0c5a36dfd4))
- Allow clippy type_complexity on fika_items cache field([2e84397](https://github.com/cebarks/quartermaster/commit/2e84397ea38b7e4558206f5a49160505773758f0))
- Complete fika_items cache invalidation and refresh button UX([2be6109](https://github.com/cebarks/quartermaster/commit/2be61094c19493c29f4316cc28d9ed43a5b73be0))
- Add missing CSS classes, variables, and toast auto-dismiss([d7be605](https://github.com/cebarks/quartermaster/commit/d7be605f40c805beb8506607cfeb02b473ae8f48))
- Frontend performance improvements([97f3dfb](https://github.com/cebarks/quartermaster/commit/97f3dfb4cf25b6ed0826f218f682ab8321d6081b))
- Four frontend mechanical fixes([3035f97](https://github.com/cebarks/quartermaster/commit/3035f97712abb219cd9670321c560f7f016531ef))
- Review fixes and tab standardization([230bd73](https://github.com/cebarks/quartermaster/commit/230bd73ab2b358f43ec49b5f021e167cff8527d8))
- Frontend cleanup — CSS, performance, UX, tab standardization (#272)([77d7332](https://github.com/cebarks/quartermaster/commit/77d73326d474c3fdbbad8f24d3437e7daa767dfa))
- Enable install button for URL and numeric mod ID input([662e4df](https://github.com/cebarks/quartermaster/commit/662e4df241ae27d32a5919b1760c03a3ba6f7f0c))
- Enable install button for URL and mod ID input (#276)([de521aa](https://github.com/cebarks/quartermaster/commit/de521aa823fe685699e59d2b40e0166c7f433cf2))
- Use checked arithmetic in client_port to prevent overflow([6d79f7d](https://github.com/cebarks/quartermaster/commit/6d79f7d2ea24eec2dfb1195110e3613994087fd1))
- Add server-side upper bound (16) on headless client scale count([9a80868](https://github.com/cebarks/quartermaster/commit/9a8086849c185f30b6d8be49f17bf47d746b21dd))
- Preserve NUMA config when form fields absent (no NUMA hardware)([22403d0](https://github.com/cebarks/quartermaster/commit/22403d03683de22e0b6c9908e1eea441c8548723))
- Allow recovery from GivenUp health status on manual restart or healthy container detection([4d37faa](https://github.com/cebarks/quartermaster/commit/4d37faaa036da18f1f45ab402f6dadbdb3e01a9a))
- Filter headless users from get_user_raid_stats (defense-in-depth)([d794847](https://github.com/cebarks/quartermaster/commit/d79484746451218743fa8e842a195a14931806e6))
- Reuse ForgeClient HTTP client for GitHub API, eliminating duplicate client and adding User-Agent([5927aae](https://github.com/cebarks/quartermaster/commit/5927aae777493cc89efe19bda8fcf24097e7da14))
- Acquire config_lock in headless background tasks([2f65cac](https://github.com/cebarks/quartermaster/commit/2f65caca1861baea382cc59c5feed31614a974d0))
- Remove all managed containers on middle deletion to prevent index mismatch([0d85a63](https://github.com/cebarks/quartermaster/commit/0d85a6375315fb1d6bfe5291231f10fbf2fb7119))
- Clean up overlay directories on headless scale-down([c7dc2a7](https://github.com/cebarks/quartermaster/commit/c7dc2a71567ebebdbcf432a423a792914e75fbac))
- Warn when convergence restarts SPT server with active player raids([07ac176](https://github.com/cebarks/quartermaster/commit/07ac176602361ac8e3ab9cd15d3a9b6f74252909))
- Headless client bugs, robustness, and polish (#277)([125a7d7](https://github.com/cebarks/quartermaster/commit/125a7d7fa7476af824817ba821237f8369d954a0))
- Correct parameter numbering in transition_request_status, add missing tests([61abd74](https://github.com/cebarks/quartermaster/commit/61abd74b359a6c79102df32972a2a2e9651ad095))
- Update requests template stub for new kanban struct fields([79d722e](https://github.com/cebarks/quartermaster/commit/79d722e262eb8dede71fae8b70ffb6430b0ec088))
- Lint cleanup — allow dead_code on RequestStatusLog, remove stale ponytail comments([55cb6e9](https://github.com/cebarks/quartermaster/commit/55cb6e9a82827b43d6748ce0344dfa41dce450f8))
- Move HTMX toggle attributes from summary to details element([b02a51a](https://github.com/cebarks/quartermaster/commit/b02a51abcba3b171fcb3496c2c181aea71f2121b))
- *(notes)* Check update_note authorization result and clean up dead_code allows([2ddd3dd](https://github.com/cebarks/quartermaster/commit/2ddd3dded175265d36bc0cbe4ba22374bcaa5bc0))
- Add /quma/raids page and deduplicate stats board counts([b38a848](https://github.com/cebarks/quartermaster/commit/b38a8480e4009f207342105eaa24bc826e92b1b1))
- Add /quma/raids page and deduplicate stats board counts (#281)([d39a3e0](https://github.com/cebarks/quartermaster/commit/d39a3e0d6c0323713ac3f6beed01c0b02648f04d))
- Headless UDP port config never applied — regex matched wrong field name([64e549e](https://github.com/cebarks/quartermaster/commit/64e549eb8a63ad981e953b15d3736cfe51a66959))
- Headless UDP port never applied — regex matched wrong field (#284)([52dea7f](https://github.com/cebarks/quartermaster/commit/52dea7fc63c8592bcf913dd446e87aa4dd146ee5))
- Add config_mgmt field to test AppState initializer([0d4ee66](https://github.com/cebarks/quartermaster/commit/0d4ee66d670cb43617e7af5f1c010ccfa2613c14))
- *(headless)* Handle missing aliases key in fika.jsonc CST([2786e66](https://github.com/cebarks/quartermaster/commit/2786e66e16fbc6b603d7d965c4b5aa959b5b17d2))
- /quma/files page renders blank due to HTMX target inheritance([b782861](https://github.com/cebarks/quartermaster/commit/b782861746d9932ba262ba162c8d207c9f847975))
- /quma/files page renders blank due to HTMX target inheritance (#287)([0531907](https://github.com/cebarks/quartermaster/commit/053190776a2d6ddf532eabca48de2c94e60cdda4))
- *(requests)* Hide install-all button on initial load (Pending tab)([6716cd0](https://github.com/cebarks/quartermaster/commit/6716cd0e0cc2630464b3c04ea2d0775747f192b6))
- *(requests)* Keep expanded row open after vote/resolve HTMX swap([35755bd](https://github.com/cebarks/quartermaster/commit/35755bd5c6871986a33d254bb33c67948ba82be3))
- Remove unused reprefix_addon_files to fix clippy([e344326](https://github.com/cebarks/quartermaster/commit/e344326e9288daa75b87158e9888f4973032d2f7))
- *(convoy)* Guard catalog endpoint on enabled state + remove stale dead_code allows([5a81abd](https://github.com/cebarks/quartermaster/commit/5a81abd7c2b8627e8d6e2cb0d076e1baf625bb56))
- *(forge)* Align Forge API client with current docs([9dfa22b](https://github.com/cebarks/quartermaster/commit/9dfa22b493fdfc3f092d7c0ddd89fb16972337a0))
- *(forge)* Align Forge API client with current docs (#290)([04ddfd9](https://github.com/cebarks/quartermaster/commit/04ddfd9831eff61445f885430e227c9cead53dc4))
- *(raids)* Use correct profile key for scav character snapshots([2744151](https://github.com/cebarks/quartermaster/commit/27441514345e1ee220fe153c6641f6a6baf5b4a1))
- *(raids)* Use correct profile key for scav character snapshots (#292)([53af1fc](https://github.com/cebarks/quartermaster/commit/53af1fc16da1b46a29def8bab8289f67079bc28e))
- *(headless)* Fully qualify Fedora registry in Containerfile (#295)([373e284](https://github.com/cebarks/quartermaster/commit/373e284cc34b129f8ac2455b31ae006a4e52c21a))
- *(ci)* Add missing permissions for release workflow (#297)([d1b2425](https://github.com/cebarks/quartermaster/commit/d1b2425f312dc142d79bcf753e5642b3416f18f1))
- *(ci)* Add missing contents:read permission for publish-crate job (#298)([13cb2bd](https://github.com/cebarks/quartermaster/commit/13cb2bd2b17a3b42048b17e66e7dcddadbea0fcf))
- *(ci)* Allow-dirty for dist CI validation (#299)([df30cc5](https://github.com/cebarks/quartermaster/commit/df30cc588dcac6e2383a2c53af57ce6e161f6c86))
- *(ci)* Remove broken git-cliff installer from release workflow (#300)([a0b487e](https://github.com/cebarks/quartermaster/commit/a0b487ecf181168d77bb4b5d04dfba5d94d3f236))

### Documentation

- Update TODO.md for convoy migration([c84c326](https://github.com/cebarks/quartermaster/commit/c84c3262d8fc47d5eba21bdc1ec4838f63b36561))
- Add AI disclosure to README and CLAUDE.md([0c87bf9](https://github.com/cebarks/quartermaster/commit/0c87bf9c5c418d8406d7d87abe7b02bc911e1b1b))
- Add CONTRIBUTING.md and Forge API notes([f0c16a6](https://github.com/cebarks/quartermaster/commit/f0c16a6c03917b06c9a366e7d4814aef8668355c))
- Add USAGE.md with CLI, web UI, and configuration reference([f51d110](https://github.com/cebarks/quartermaster/commit/f51d1109708d28249910f53e817d1c0b7123655a))
- Fix accuracy issues across README, USAGE, CONTRIBUTING, TODO, CLAUDE([87e97e8](https://github.com/cebarks/quartermaster/commit/87e97e84bd95c39d1aa0ea0044f5dcce97996c11))
- AI disclosure, CONTRIBUTING, USAGE guide, and accuracy fixes (#274)([5304d40](https://github.com/cebarks/quartermaster/commit/5304d40d0a38eb24db8105ca6f26880dec15f9bc))

### Features

- Add display server toggle to headless settings (#229)([a10eea7](https://github.com/cebarks/quartermaster/commit/a10eea784456daa406846e2650552ecf7ce233f3))
- Cache /setup/mods.zip on disk with background rebuild (#234)([f4207cd](https://github.com/cebarks/quartermaster/commit/f4207cd977f84f729c7c02967da4e5d1b1de8af0))
- Predefined modsync groups (default + no-headless) (#235)([b5f8d86](https://github.com/cebarks/quartermaster/commit/b5f8d86d887a2d9658a4edc282ffb218c53f2fbf))
- Configurable file filtering for setup mods.zip (#238)([adb152f](https://github.com/cebarks/quartermaster/commit/adb152fac25c549c6f32807930001b9dba5f1960))
- NUMA-aware scheduling for headless containers (#239)([f8a6d3e](https://github.com/cebarks/quartermaster/commit/f8a6d3e677f2127d596baf23eec716be398a7f95))
- Headless admin page with NUMA config (#243)([24d1967](https://github.com/cebarks/quartermaster/commit/24d196754241603a24808f9a06c19bc0fb43d764))
- Headless readiness gate + dashboard card (#245)([54b7ee3](https://github.com/cebarks/quartermaster/commit/54b7ee3c49a9a345387e1e3a223de66e8d57de02))
- Headless client mod sync (#248)([2f54bf8](https://github.com/cebarks/quartermaster/commit/2f54bf843c27c6bdbb9260907e699f3f1bb1d6c1))
- Add missing SVM quest fields + sync script (#251)([86e3044](https://github.com/cebarks/quartermaster/commit/86e3044b26b8b8e3d63c6000f513fc46897db8da))
- Headless client actions, force converge, and log deep-links (#252)([532d3f5](https://github.com/cebarks/quartermaster/commit/532d3f58cd7b98b8088d4552a90e99c201aa6ce7))
- Add UPnP config option for headless clients (#253)([ca5a383](https://github.com/cebarks/quartermaster/commit/ca5a383f66178aa57453790e6696695318e4ed9e))
- Exclude headless profiles from raid stats (#255)([e0c506a](https://github.com/cebarks/quartermaster/commit/e0c506a6d924c9411bfec787d195ee6376d13b7d))
- Move disabled mods to stash directory instead of .disabled suffix (#256)([9850905](https://github.com/cebarks/quartermaster/commit/9850905e781ff7a3e7e5cd82c86d4f5e9929ba9a))
- Make container stop timeout configurable (#258)([0c14e39](https://github.com/cebarks/quartermaster/commit/0c14e3908f821e8c43a6f8a6e398b0ab37ae0a84))
- Add DB migration for URL/file install support([b59f4bc](https://github.com/cebarks/quartermaster/commit/b59f4bc2b6165580747f5066aee887b363c88734))
- Add ModSource enum and update InstallRequest for URL/file installs([1335b7c](https://github.com/cebarks/quartermaster/commit/1335b7c1704181a19f6b7df8cfd7fc5e824df661))
- CLI install from URL and local file path([6368ac0](https://github.com/cebarks/quartermaster/commit/6368ac03287847342418b29ccd66100c455e8740))
- Queue support for URL/file installs([36a5c37](https://github.com/cebarks/quartermaster/commit/36a5c37af60a894dab6380553dc48424715a1701))
- Web UI install from URL([bc088e7](https://github.com/cebarks/quartermaster/commit/bc088e7f69abafcd331bae821579c4f82263e841))
- Show source info in mod UI, hide update button for non-Forge mods([53c0e04](https://github.com/cebarks/quartermaster/commit/53c0e04636eaa5f437e0f40b218711b26eb3ad4c))
- Queue archive cleanup and orphan sweep([ba5b57a](https://github.com/cebarks/quartermaster/commit/ba5b57a05ee1d22690eae35d7d19ec04af7085bb))
- Comprehensive Fika API integration (#261)([53b0327](https://github.com/cebarks/quartermaster/commit/53b032727925a90a0e10a5d8026d0eba207c16bc))
- Async cached integrity checks with parallel hashing (#265)([01f10bd](https://github.com/cebarks/quartermaster/commit/01f10bd85c341484d141cec823e343a3bb74027e))
- Install mods from URL or local file path (#266)([f7659ce](https://github.com/cebarks/quartermaster/commit/f7659ced9e2f5c2f2e736721ced9bd2fb779ca82))
- *(convoy)* Add mod_groups table and group_id column on installed_mods([85f8c0d](https://github.com/cebarks/quartermaster/commit/85f8c0d1ff635e6de59a5d6f6a096e4c6b583dfc))
- *(convoy)* Add ConvoyConfig type and modsync-to-convoy config migration([24fd9e3](https://github.com/cebarks/quartermaster/commit/24fd9e3a3d8dc4b8134ec13da6e9c3c8a36e3078))
- *(convoy)* Catalog generation with cached background rebuild([bfb9e3a](https://github.com/cebarks/quartermaster/commit/bfb9e3a02e741701fad885f5274ee6b847f827b7))
- *(convoy)* Catalog and download API endpoints([17b13fd](https://github.com/cebarks/quartermaster/commit/17b13fda97b17c2e63da29a38ce63359e4155bbd))
- *(convoy)* Invalidate catalog cache on mod lifecycle events([fe8b99a](https://github.com/cebarks/quartermaster/commit/fe8b99a1df3b696afd8e75b4c600b63ab9369154))
- *(convoy)* Web UI with groups management, mods view, and catalog preview([d2b281c](https://github.com/cebarks/quartermaster/commit/d2b281ce5454726044ab96b0adc5020a7bab7ed5))
- *(convoy)* Startup migration from modsync groups to DB([645e781](https://github.com/cebarks/quartermaster/commit/645e781f310810764fafc554700c59ce1aa391b9))
- *(convoy)* Update join flow to reference convoy instead of narconet([1dd1bf3](https://github.com/cebarks/quartermaster/commit/1dd1bf3f87931552a1ad42b442b570652db86cd7))
- *(convoy)* Is_excluded_from_headless uses DB groups instead of config([eb8ec9b](https://github.com/cebarks/quartermaster/commit/eb8ec9bb1a2aacba95c25195959a47629d96a288))
- *(fika)* Add senditem/senditemtoall/get_items API methods([a954ead](https://github.com/cebarks/quartermaster/commit/a954eade29c97397ef80559c724eadf853ad0b76))
- *(rbac)* Add items.give permission for admin item-giving([d70d0fe](https://github.com/cebarks/quartermaster/commit/d70d0fefeecb3307d1db5da393da16bb9bddc0f3))
- *(state)* Add fika_items cache with Arc<HashMap> for cheap reads([fc1e982](https://github.com/cebarks/quartermaster/commit/fc1e982fe4a84807689c39299d18c9986312d2c0))
- *(cache)* Invalidate fika items cache on mod changes([9772d05](https://github.com/cebarks/quartermaster/commit/9772d053a5006c2dd39987c36829f575efdc2a56))
- *(web)* Add give-items handler with search, send, and cache refresh([dab225d](https://github.com/cebarks/quartermaster/commit/dab225d682eeeb8322b4d34d9ec5d6cea0fefa83))
- *(ui)* Add give-items page with item search([1a17eba](https://github.com/cebarks/quartermaster/commit/1a17eba402a37e81401f162862dd36403c7b9f8f))
- *(nav)* Add Give Items link to admin dropdown([387f8ca](https://github.com/cebarks/quartermaster/commit/387f8ca710d5d460a14bc5959ff4876c779f8ada))
- Admin page for giving items to players via Fika (#271)([233a012](https://github.com/cebarks/quartermaster/commit/233a012e0920b495010b170d3457e660530dadcd))
- Add RequestStatus enum, status log table, and transition functions([8a7b54f](https://github.com/cebarks/quartermaster/commit/8a7b54f88c24f8956ddd9af96445bdd046da6f28))
- Update request handlers for 5-status lifecycle([897f24c](https://github.com/cebarks/quartermaster/commit/897f24c9d96a7b6b2f4fe052a1fca1cc2d8f84a5))
- Link queue cancel/apply to request status transitions([5d77489](https://github.com/cebarks/quartermaster/commit/5d77489005ac2af80724f589068db005df3e495d))
- Cross-cutting request status hooks in ops.rs([7292755](https://github.com/cebarks/quartermaster/commit/72927550fb66f4eac7ca8af14a5495ae56da5748))
- Kanban UI for requests, per-status actions, history timeline([a7152c7](https://github.com/cebarks/quartermaster/commit/a7152c79d01e89e29046f1bdbf19c350d8f480e8))
- *(notes)* Add notes table migration and notes RBAC permissions([e891ef1](https://github.com/cebarks/quartermaster/commit/e891ef1d6b7ab716a3005e8be7cc1dece9b460f5))
- *(notes)* Add notes CRUD database module([bbf06a7](https://github.com/cebarks/quartermaster/commit/bbf06a7e18a759282d301835bfb7aa95ce087cdd))
- *(notes)* Add markdown template filter with XSS sanitization([847bba7](https://github.com/cebarks/quartermaster/commit/847bba73432a3e016afc99c920cc38e3008d4f84))
- *(notes)* Add notes page with CRUD handlers, templates, and nav([f1450ae](https://github.com/cebarks/quartermaster/commit/f1450ae4498f446c723af289414c3ca20384191d))
- Add notes page with markdown and RBAC (#279)([be1f57d](https://github.com/cebarks/quartermaster/commit/be1f57d7d6f3e07c050bedac8e778e0b929975d3))
- Mod request lifecycle redesign with kanban UI (#282)([6aad06f](https://github.com/cebarks/quartermaster/commit/6aad06f66245176fa84f9b3a31d7eb3601ef33bc))
- *(config)* Add config_mgmt module with git CLI-based history repo([344f423](https://github.com/cebarks/quartermaster/commit/344f423d4c7ab081bac9ed26433f8dd8245a9e6e))
- *(config)* Add ModsConfigEdit RBAC permission([efbb3cb](https://github.com/cebarks/quartermaster/commit/efbb3cb3b4907ce61a4a2cba08f8cd0173094bac))
- *(config)* Integrate ConfigManager into AppState and NavContext([2d0e551](https://github.com/cebarks/quartermaster/commit/2d0e551decec34cc4712b437da31e8f178a7e23d))
- *(config)* Add web handlers and routes for config management([d75e492](https://github.com/cebarks/quartermaster/commit/d75e492c935868a33e060bb7b2519a83f796693e))
- *(config)* Add config management templates, nav link, and mod detail section([ac4d67c](https://github.com/cebarks/quartermaster/commit/ac4d67c972b56782d7f1be8adca68e19a97bcc3d))
- Add mod config management (#283)([5f22728](https://github.com/cebarks/quartermaster/commit/5f22728ba80631ea178459d67e6327437c20cf9f))
- *(headless)* Add alias field to ClientView from Fika config([5db6d21](https://github.com/cebarks/quartermaster/commit/5db6d21ec91832872a9843cecb73ef87135df1e3))
- *(headless)* Display client aliases in UI([c3bb26a](https://github.com/cebarks/quartermaster/commit/c3bb26a8fcb5b0ade150f105cff575fa85369aac))
- *(headless)* Add web UI for renaming clients via Fika aliases([a2cbc22](https://github.com/cebarks/quartermaster/commit/a2cbc2271bd9b5af012d210d5d0f8720676bc428))
- *(headless)* Add CLI 'quma headless rename' command([d85268d](https://github.com/cebarks/quartermaster/commit/d85268de5c8aef5f8d9fed1a1aba3e3e14c4bdc1))
- *(headless)* Show client aliases in CLI status output([2c42ead](https://github.com/cebarks/quartermaster/commit/2c42eadc771a0adb02e2595c8581553f5058af1c))
- Rename headless clients via Fika aliases (#285)([99f46a2](https://github.com/cebarks/quartermaster/commit/99f46a2941329b6f6c088fc1e436eb2cd54b2e65))
- Add headless.physical_cores_only config option([33a8a90](https://github.com/cebarks/quartermaster/commit/33a8a9083b2fe5e5c69334439135fe4dfa50f1a7))
- Add headless.physical_cores_only config option (#286)([5f1a1f1](https://github.com/cebarks/quartermaster/commit/5f1a1f113445715903d0eb8bdf735bb04ee14186))
- *(requests)* Add time_ago Askama filter for relative timestamps([59e937c](https://github.com/cebarks/quartermaster/commit/59e937c6dd6cd037a1f55e53f84a8c96268adb6d))
- *(requests)* Replace kanban CSS with compact table styles([b738316](https://github.com/cebarks/quartermaster/commit/b7383163369e58cec5a346daf68d190dad66d3ae))
- *(requests)* Replace kanban cards with compact tabbed table([149344d](https://github.com/cebarks/quartermaster/commit/149344d6c6ecd2a2ef697cbc5e924e205df6f622))
- *(requests)* Add tab body endpoint for HTMX tab switching([1f012dc](https://github.com/cebarks/quartermaster/commit/1f012dc46ce87dde45548aa4101554cb856285cb))
- Redesign requests page from kanban to tabbed table (#288)([21a8f19](https://github.com/cebarks/quartermaster/commit/21a8f1963228280477c882540decb9db72530b81))
- Add `quma reindex` to rebuild file tracking from Forge archives([9a80828](https://github.com/cebarks/quartermaster/commit/9a80828e217e2893bf711edc249d28226c6d75d2))
- Add quma reindex command (#289)([82d472a](https://github.com/cebarks/quartermaster/commit/82d472a966fad3aa7e0ac6ff418397c36141811f))
- *(convoy)* Use DB id as universal mod identifier([70a9dad](https://github.com/cebarks/quartermaster/commit/70a9dad9ddb971a28996af93073b3eb381cb5060))
- *(convoy)* Add logging to sync handlers and catalog rebuild([6591902](https://github.com/cebarks/quartermaster/commit/65919024605229038f04fac24efec7f15440e7f2))
- *(convoy)* Embed Convoy DLL in join bootstrap ZIP([5b138b2](https://github.com/cebarks/quartermaster/commit/5b138b25cd78f3a7063a55372fb51d00515081b2))
- *(convoy)* Add sync tracking DB tables and queries([144a208](https://github.com/cebarks/quartermaster/commit/144a208b4f2e0f695b91bc325aaa5c6bea813a60))
- *(convoy)* Add sync event logging and report endpoint([87c1723](https://github.com/cebarks/quartermaster/commit/87c1723347b9bfe2a7015833f8cb22b24ffb30d5))
- *(convoy)* Add sync status dashboard tab([704286e](https://github.com/cebarks/quartermaster/commit/704286ebc4a2d5edae2ddf5c15bc35c36d0d7d73))
- *(convoy)* Add settings tab with enable/disable and exclusions([9f8ddf5](https://github.com/cebarks/quartermaster/commit/9f8ddf59da613e240cd3da11830f54230b2286b4))
- *(convoy)* Disk-cached mod downloads with 15-min TTL([7d3058c](https://github.com/cebarks/quartermaster/commit/7d3058cfe0c6991fcadab39258d9a006d34ef03d))
- *(convoy)* Disk-cached mod downloads with 15-min TTL (#296)([48a517d](https://github.com/cebarks/quartermaster/commit/48a517ded2de9d6c90d9f4e14495f9e419a2a380))
- Minimal headless container with wine-cachyos (#291)([16293d1](https://github.com/cebarks/quartermaster/commit/16293d1bbe415d9fa4545c07a6559e7c468d529f))
- Add CI workflow for headless image builds([abce6bd](https://github.com/cebarks/quartermaster/commit/abce6bd8b17f5c56abf37ccd68b18c70ad654861))
- Minimal headless container with wine-cachyos (#291)([5ceb076](https://github.com/cebarks/quartermaster/commit/5ceb07666ef6c32531c40e548ad2834733dc24f0))
- Replace NarcoNet with Convoy mod delivery system (#273)([7a0d682](https://github.com/cebarks/quartermaster/commit/7a0d682f5e88451eebdd614e55b7c4d017bb0881))

### Miscellaneous

- Add jscpd linting and reduce codebase duplication (#233)([6a6b5f7](https://github.com/cebarks/quartermaster/commit/6a6b5f7a0798a0ef362e0113c1e4900469fffee1))
- Clean up TODO, CLAUDE.md, and README for current state (#249)([23bdc1e](https://github.com/cebarks/quartermaster/commit/23bdc1efc0f5eebbc6dbfcd9c408314be27d4ffd))
- Allow clippy::too_many_arguments on insert_mod([bb12126](https://github.com/cebarks/quartermaster/commit/bb121265f8fad8e6eb6c13dec463895a038d97df))
- Update TODO.md — mark completed frontend items([190616d](https://github.com/cebarks/quartermaster/commit/190616dc15b689a1ea29318ab9a34ad384ec9818))
- Note /quma/raids 500 on empty state([fbcc5d5](https://github.com/cebarks/quartermaster/commit/fbcc5d5aee1f4bc505b7b0106a4c6b83c8d9ffd3))
- Remove unused indicatif dependency([a81a459](https://github.com/cebarks/quartermaster/commit/a81a459cd4d2b6cfa2b6e8586e93d6dc58f8bc56))
- Remove rayon dep, use sequential iter for integrity check([13c486c](https://github.com/cebarks/quartermaster/commit/13c486c958eb4a83838ef41e3c8b5c2f7ef9c193))
- Delete dead list_addons_with_file_counts, remove blanket allow(dead_code)([78300fc](https://github.com/cebarks/quartermaster/commit/78300fc8efcb83c3c9cac07c707b7ffbad90b6fa))
- Delete dead LogBroadcast::recent() and write-only buffer, replaced by DB log API([5b14872](https://github.com/cebarks/quartermaster/commit/5b1487223b9d260245251a4a385cea098b767328))
- Remove blanket allow(dead_code) from fika modules, delete dead items([3d38075](https://github.com/cebarks/quartermaster/commit/3d38075f3d01067e2f197eb0b5312d6dd72597b8))
- Remove blanket allow(dead_code) from SVM modules, add targeted allow([8c63263](https://github.com/cebarks/quartermaster/commit/8c63263770599a6c0892df619bc34b4f37995501))
- Remove dead code, unused deps, blanket allows (#275)([0ae02b7](https://github.com/cebarks/quartermaster/commit/0ae02b77ff3384cf83194994bade68f66fd18d84))
- Remove completed headless items from TODO.md([34bbca9](https://github.com/cebarks/quartermaster/commit/34bbca9e4ba53eab1ed98e19cb581dc8cda8b3ae))
- Remove Forge API token support([6d95c91](https://github.com/cebarks/quartermaster/commit/6d95c91c3f7b8d4acede66fbe103c6ade9947ddf))
- Remove Forge API token support (#278)([464712e](https://github.com/cebarks/quartermaster/commit/464712ef7fa2ff3886bfbf79eff4fd594f375381))
- Bump num-bigint 0.4.7→0.4.8 (yanked) and reorganize TODO([433ea92](https://github.com/cebarks/quartermaster/commit/433ea929423ecd2c6f2e533638c0739442732a30))
- Bump yanked num-bigint and reorganize TODO (#280)([a9e9ccf](https://github.com/cebarks/quartermaster/commit/a9e9ccfc7aee4043af3ef7daccdef79961199b12))
- Remove unused gix dependency, use git CLI instead([0968228](https://github.com/cebarks/quartermaster/commit/09682282a078b1d78bf514efbb1d1288cbadfee7))
- Update TODO — mark config management done, note flash message bug([3d39a5e](https://github.com/cebarks/quartermaster/commit/3d39a5e7838f0fd3a49b29133c7e90cf08507e06))
- *(requests)* Remove dead template and orphaned CSS from kanban layout([3daa492](https://github.com/cebarks/quartermaster/commit/3daa492f7a5f0d92c3c0d522784e8291937a9cdb))
- Update TODO.md — mark completed convoy items([5ba2a1e](https://github.com/cebarks/quartermaster/commit/5ba2a1e2371e61f8e11448efd68d13928ee4c0be))

### Performance

- Stream mods.zip via NamedFile for faster downloads (#263)([84e214a](https://github.com/cebarks/quartermaster/commit/84e214accda5d80bc47146c9fcf3527414580c56))

### Refactoring

- Deduplicate HTMX templates and handler logic (#246)([8444b21](https://github.com/cebarks/quartermaster/commit/8444b2143824ff069ecc0c99097203155b9eaa1c))
- Remove NarcoNet/modsync code, convoy is the sole sync system([a09698b](https://github.com/cebarks/quartermaster/commit/a09698b7eda6d16e1f5c9387b446dae508fb9f5c))

### Testing

- Add tests for URL/file install path([b9a6c10](https://github.com/cebarks/quartermaster/commit/b9a6c10a66e237803e148025f0f24efd045ebe11))
- *(give-items)* Add unit tests for search filtering and validation([4f9ad0b](https://github.com/cebarks/quartermaster/commit/4f9ad0bd98cf6cc1311abb010638143b99543d8c))
- *(config)* Add unit tests for ConfigManager([26ed7be](https://github.com/cebarks/quartermaster/commit/26ed7be1a10a14e1646dcf1253cf323f99802191))

### Merge

- Resolve TODO.md conflict with main([2ab0448](https://github.com/cebarks/quartermaster/commit/2ab0448665119746d2aa61b4f2d1404feb2c633c))
- Resolve conflict — renumber request lifecycle migration to 013([9044fc2](https://github.com/cebarks/quartermaster/commit/9044fc24dd39044abf7595eb9c402bbce39647b5))
- Resolve conflict with main — renumber migration to 014([affb3b3](https://github.com/cebarks/quartermaster/commit/affb3b3724635e9be9329ceb54cf4e963c129858))
- Resolve conflicts with main — renumber migrations, integrate new features([c2765f5](https://github.com/cebarks/quartermaster/commit/c2765f5cffe9d2f6df00cd0ebfee5f463d2244b5))

### Polish

- Show player names instead of session IDs in dashboard headless widget([ad77c3d](https://github.com/cebarks/quartermaster/commit/ad77c3d3564ffad1a6d545b07a9c65a7d8eb1fc7))
- Display recent headless session stats on client detail page([7052c72](https://github.com/cebarks/quartermaster/commit/7052c7292c1654b529fcfe943cf428313a4de94e))

### Security

- Guard source_url href against non-http schemes([55f17fd](https://github.com/cebarks/quartermaster/commit/55f17fdf98d8c605e0fba43857d1180021adc576))
## [0.2.0] - 2026-07-03

### Bug Fixes

- Add contents:read permission to publish-crate workflow([40364d8](https://github.com/cebarks/quartermaster/commit/40364d8ff90c4b82b14a067deaf9c5b56a7cf6d7))
- Restrict CI push trigger to main to prevent duplicate runs (#69)([27bd47e](https://github.com/cebarks/quartermaster/commit/27bd47e8e1d0171f71f951f8da6f8ffeedce274d))
- Remove accidental .venv symlink (#82)([5a87d8a](https://github.com/cebarks/quartermaster/commit/5a87d8adc167ff4fff04fea81d14e4c9482c9adf))
- Correct SPT side values and end-raid profile paths([fa1f2d4](https://github.com/cebarks/quartermaster/commit/fa1f2d4abaf68fbaa6e7209b686b622c4f1209d8))
- Address final review findings([ed64159](https://github.com/cebarks/quartermaster/commit/ed641591d542fae2c212c9220c823afac028342e))
- Remove unmaintained rustls-pemfile (RUSTSEC-2025-0134) (#94)([ec704de](https://github.com/cebarks/quartermaster/commit/ec704de0c159aa3ad9decda806b7e49242658a24))
- Update comments to reference NarcoNet instead of ModSync (#97)([c66fcff](https://github.com/cebarks/quartermaster/commit/c66fcffcf12987ae83936c93ee277b954ebd51a6))
- DB transactions, path validation, and broken redirects (#102)([3518d56](https://github.com/cebarks/quartermaster/commit/3518d56ad7daa93742f1f2b046d37aa1348c000f))
- Type-safe queue actions, HTTP timeouts, logging robustness (#103)([4f99c57](https://github.com/cebarks/quartermaster/commit/4f99c57397f56813b51ea3394073ca7d41e1de75))
- Narrow DB lock scope, parallelize updates, fix process leak, restrict logs (#106)([5b4095a](https://github.com/cebarks/quartermaster/commit/5b4095a8108359d228c5d67f19ac7c001122dc32))
- Streaming file hash, raid tracker lock scope, cascade FKs (#105)([6439df9](https://github.com/cebarks/quartermaster/commit/6439df96050a4fc414e1596429c3741f37fecf3c))
- Narrow DB lock scope in proxy player registration (#111)([e1e9c26](https://github.com/cebarks/quartermaster/commit/e1e9c26aa4c61a760dcdd21f0b0bcf3f851185c7))
- Add missing /quma prefix to logs page API paths([00ce084](https://github.com/cebarks/quartermaster/commit/00ce08457d0cf6ca6db70b78c8f0882ad9142525))
- Add missing /quma prefix to logs page API paths (#116)([299fac0](https://github.com/cebarks/quartermaster/commit/299fac058c81b9e717b7864791b8898e1c282441))
- Profile stats — add deaths, fix survival rate double-count, fix scav kills key([50c0352](https://github.com/cebarks/quartermaster/commit/50c0352d2831cc7362fd508cba1792684e2aa0f7))
- Item categories use bare locale IDs, merge handbook prices for currencies([e20014c](https://github.com/cebarks/quartermaster/commit/e20014cae5b9c388cbd59b5827a4456ac1109ef2))
- Address review findings — urlencode, single handbook parse, sort cleanup([c2d3d34](https://github.com/cebarks/quartermaster/commit/c2d3d341d6b235a6b01ae73156647df640a63cd5))
- Profile page — stats, categories, stash sorting & refresh (#120)([77f2906](https://github.com/cebarks/quartermaster/commit/77f2906e186b1c103ce3f67afc1b1631596a4067))
- Mods page sort — duplicate query param from ambiguous hx-include selector([f165a72](https://github.com/cebarks/quartermaster/commit/f165a729122da54b93cb59cc08a3ed3bbc0d2361))
- Mods page sort — duplicate query param (#124)([1561dce](https://github.com/cebarks/quartermaster/commit/1561dce536d28309077175e10ed1f46b0bcb278d))
- Strip Forge auth token from external download URLs (#125)([b7192ad](https://github.com/cebarks/quartermaster/commit/b7192ad7fbe0b32a3438e40e2194a9ca55f5d9ef))
- SVM detection — correct path prefix and flexible directory matching (#126)([ade6369](https://github.com/cebarks/quartermaster/commit/ade6369672ad33aafdce9bb739be4ea6e3a690d2))
- *(rbac)* Add #roles-content wrapper div for HTMX targeting([c9f5343](https://github.com/cebarks/quartermaster/commit/c9f534368012036447088f2ac1b1c6a2ae534063))
- *(rbac)* Suppress dead_code warnings on API methods reserved for future use([405fd94](https://github.com/cebarks/quartermaster/commit/405fd946d751c06f9ea0c7a2f2d36b8a7b5a93b0))
- *(rbac)* Align template permission checks with handler requirements([be2ac8b](https://github.com/cebarks/quartermaster/commit/be2ac8be8bd6ae8905310f33a9eaee235de09831))
- *(rbac)* Template/handler permission mismatches, login handler async DB access, clippy fix([4df39bf](https://github.com/cebarks/quartermaster/commit/4df39bf38fb7efb76a6f0b561ec5b6fde2080968))
- Code review issues — permission guards, validation, transaction safety([e74f404](https://github.com/cebarks/quartermaster/commit/e74f404c2d34ad7596c173ada68865a8855cad70))
- *(modsync)* Review fixes — slug lookup, headless warning, XSS in badge([831b20e](https://github.com/cebarks/quartermaster/commit/831b20e8739e0c09a92f5c9b5238e70eb654bc06))
- *(modsync)* Review fixes — merge overrides, dedup groups, config path, slugify, web::block, headless badge, dedup parse_opt_bool([ef7465e](https://github.com/cebarks/quartermaster/commit/ef7465e6b701140e9bc4bfe172106e550b3653d6))
- Resolve rebase conflicts — Permission::ModsyncManage auth migration([68ac59c](https://github.com/cebarks/quartermaster/commit/68ac59cd76a45872d3e904b196dabe8140905dc8))
- Server shown as down when running, queue not clearing after apply([8fd5183](https://github.com/cebarks/quartermaster/commit/8fd5183cac1b44220d3935fe48d7c06d95a2e592))
- Server shown as down when running, queue not clearing after apply (#130)([6dc41fc](https://github.com/cebarks/quartermaster/commit/6dc41fcc10e21b480a7cce0dfb729f0bfb84da8f))
- Dashboard UI bugs — container card, mods rendering, live logging (#133)([bc97d7f](https://github.com/cebarks/quartermaster/commit/bc97d7fb296be1ccc37e366494725ac582ebf1af))
- Deny unwrap_used in production code, replace all runtime unwraps (#131)([5afbc18](https://github.com/cebarks/quartermaster/commit/5afbc18a449804792739339eb98393f87dfec45e))
- Exclude disabled and client-only mods from load failure check([43c0c09](https://github.com/cebarks/quartermaster/commit/43c0c09d42f443ba64395f3a8c83f67b51c8a6b7))
- Quests filter always shows controls when profile has quests([664b819](https://github.com/cebarks/quartermaster/commit/664b8197fa172b86b054544e70d0f2ac719ce447))
- Deduplicate filter in check_mod_loads, combine DB queries in dashboard([b62c46c](https://github.com/cebarks/quartermaster/commit/b62c46cc51c4f6f21a198fe41477f17419784699))
- Load failure false positives and quests filter trap (#136)([4357494](https://github.com/cebarks/quartermaster/commit/4357494bba7c109f1d0c16863d26b24df7e9c5d0))
- Update headless_list_loads test to expect redirect([c0de358](https://github.com/cebarks/quartermaster/commit/c0de358972aca85156bb9e15f68a8737066c8aa6))
- Fall back to Podman rootless socket (#148)([4e874cf](https://github.com/cebarks/quartermaster/commit/4e874cfeb0755e4dc2c56c491d40ba3b9fa1f391))
- Headless client stability improvements (#149)([691e45b](https://github.com/cebarks/quartermaster/commit/691e45b155be746c2d9e98d48c746f2e9ca279f5))
- Serve static assets without auth (#151)([1c73ebc](https://github.com/cebarks/quartermaster/commit/1c73ebcad88c375068ac59908014ea38f1964954))
- Set Content-Type on static assets so browsers apply CSS/JS (#154)([4351d29](https://github.com/cebarks/quartermaster/commit/4351d294a79011cad96b074997e1ae7a79287105))
- Prevent error info leakage and add missing transaction in requests handler([a4e5166](https://github.com/cebarks/quartermaster/commit/a4e5166e8d18d7b9ed8109eb388722d35da70acd))
- Prevent error info leakage and add missing transaction in requests handler (#157)([7034406](https://github.com/cebarks/quartermaster/commit/70344061899c15eb5562b5607d698f79b2083ed8))
- Add confirmation prompt to `remove` command([9b14c15](https://github.com/cebarks/quartermaster/commit/9b14c15d27dfc0b6d62a5ef6af7ce523e714231e))
- Add confirmation prompt to remove command (#158)([2747106](https://github.com/cebarks/quartermaster/commit/27471061519eea434f1100a9152f799634e51350))
- Reduce DB lock contention and memory usage in runtime file scan([765aacf](https://github.com/cebarks/quartermaster/commit/765aacf78cbb6743ce42cf130af0fb170ed4096c))
- Reduce DB lock contention and memory usage in runtime file scan (#159)([9f09959](https://github.com/cebarks/quartermaster/commit/9f09959f3bc3a2e251dfdf596f228018cde46e2f))
- Wrap migration + version bump in a single transaction([ac1364e](https://github.com/cebarks/quartermaster/commit/ac1364e1910d3e64c3c9307bc1da927de7ca8ae0))
- Wrap migration + version bump in a single transaction (#160)([5aa9a41](https://github.com/cebarks/quartermaster/commit/5aa9a4140b356c3edef61326ad823793e15eaf2d))
- Harden Forge API client against token leak and serialization mismatch([3d80291](https://github.com/cebarks/quartermaster/commit/3d80291aa176d771de073a9c1e11bdf8d6118eb6))
- Harden Forge API client against token leak and serialization mismatch (#161)([dd13f68](https://github.com/cebarks/quartermaster/commit/dd13f68e5d5d003c1a8665ddc72657e194d1f306))
- Skip conflicting dependencies during mod install([17b86c8](https://github.com/cebarks/quartermaster/commit/17b86c894298ab9da6c3bcd78d6f872e5aea5942))
- Skip conflicting dependencies during mod install (#163)([e0dff7f](https://github.com/cebarks/quartermaster/commit/e0dff7f3c45b2c1ebea37ec1b16428497fdd196e))
- Harden 7z archive extraction against path traversal and anti-items([b8c3990](https://github.com/cebarks/quartermaster/commit/b8c39907303b233f7b06134225d05d089f0b4d1f))
- Harden 7z archive extraction against path traversal and anti-items (#168)([ab0187d](https://github.com/cebarks/quartermaster/commit/ab0187d10975f91765a59d0f7b2b0049d0438344))
- Skip symlinks in recursive directory walkers to prevent infinite recursion([62df04c](https://github.com/cebarks/quartermaster/commit/62df04c0b127856b0dca9e0d5ea57ef038bcd412))
- Skip symlinks in recursive directory walkers (#162)([ad55117](https://github.com/cebarks/quartermaster/commit/ad551173faab86ca3e044ef871d55cdd2e4a1e7a))
- Prevent partial filesystem state on mod update failure([43091e7](https://github.com/cebarks/quartermaster/commit/43091e7a2f8ab36d01e17430e48cb348adbf58d8))
- Prevent partial filesystem state on mod update failure (#164)([539f450](https://github.com/cebarks/quartermaster/commit/539f4501e337ae038f13eb84c886ac8c63c0ceac))
- Use staging directory in install_mod_from_archive to prevent orphaned files([1d6325b](https://github.com/cebarks/quartermaster/commit/1d6325be44d0c14bcc74cf531bfccf168e3b103c))
- Use staging directory in install to prevent orphaned files (#165)([c97b0d3](https://github.com/cebarks/quartermaster/commit/c97b0d38b68de31ef5a5e14dbdfad8d38034bdfa))
- Move filesystem renames inside DB transaction for disable/enable mod([8cffe38](https://github.com/cebarks/quartermaster/commit/8cffe384be16077e399e93a1f7c18c950838047d))
- Move filesystem renames inside DB transaction for disable/enable mod (#166)([1d4ea0f](https://github.com/cebarks/quartermaster/commit/1d4ea0fa3a2b90c56d935f246ccfd947bf8bd320))
- Add crash recovery for async mod updates([33cbd6d](https://github.com/cebarks/quartermaster/commit/33cbd6d9c7c066fd2a8b84e1d816edd0953400da))
- Add crash recovery for async mod updates (#167)([a503a66](https://github.com/cebarks/quartermaster/commit/a503a66a698f36cf0be004105bf114cd92005463))
- Close TOCTOU races in mod install/update/remove handlers([bce0b35](https://github.com/cebarks/quartermaster/commit/bce0b35d9f0aa9538d6c2d3ff421fdb6eae976e0))
- Close TOCTOU races in mod operation handlers (#170)([6f6483d](https://github.com/cebarks/quartermaster/commit/6f6483d916e0a7c25da9f34935f9c96450621ded))
- Raise extraction size limits and show full error chain in queue (#172)([afe4af5](https://github.com/cebarks/quartermaster/commit/afe4af5c2444fae83997d7f9beeddb32906d1cb9))
- Harden headless client entrypoint for container restarts (#175)([a30b823](https://github.com/cebarks/quartermaster/commit/a30b8231d95578f1e5c01ed4021d1550a835ad62))
- Restart headless containers after SPT server restart (#178)([294045f](https://github.com/cebarks/quartermaster/commit/294045f9d4f4dcfa71f4489118652915d964d571))
- Use shared config in client supervisor to prevent ghost entries (#180)([30996dc](https://github.com/cebarks/quartermaster/commit/30996dc526940963317c9aa22802a132d2e78556))
- Prevent logs page from freezing browser (#181)([838267a](https://github.com/cebarks/quartermaster/commit/838267a95988c9c6d72137998bfb16c464908a16))
- Always start ClientSupervisor when Fika and Podman are available (#183)([ac0f9fc](https://github.com/cebarks/quartermaster/commit/ac0f9fc9c655dd83e791b9480a2f030b42466435))
- Rewrite hardcoded backend URLs in SPT proxy responses (#187)([f72762a](https://github.com/cebarks/quartermaster/commit/f72762ad1de3a1f7253c77d7b92cf68b36ce4ed8))
- Accept 'title' field in Forge API category response (#188)([522f5fa](https://github.com/cebarks/quartermaster/commit/522f5fa7c8de6b82ce8e41202d5589ac702718d0))
- Select latest mod version by ID instead of array position (#189)([93a46db](https://github.com/cebarks/quartermaster/commit/93a46db280a72940651428307d0b206bdcb92ea0))
- Request all versions from Forge API to prevent stale updates (#192)([f591d75](https://github.com/cebarks/quartermaster/commit/f591d7576ba65f7cefa29f99eb7cfea2da204195))
- Handle missing config file and TLS auto-cert validation (#193)([83ab2f3](https://github.com/cebarks/quartermaster/commit/83ab2f36433f1ed337135f54a18cb46e7178085a))
- Resolve pre-commit hook logging check failures (#191)([b26cdb7](https://github.com/cebarks/quartermaster/commit/b26cdb76eec77258bee3a46870dfc4191359bb66))
- Match loaded mods by package.json name instead of Forge display name([1184448](https://github.com/cebarks/quartermaster/commit/1184448b83f7572b36f5b9de4d79cd7c19edeb23))
- Match loaded mods by package.json name instead of Forge display name (#194)([9ade831](https://github.com/cebarks/quartermaster/commit/9ade8316d70715d48e2536f2fddd0a8cbcec8fbf))
- Normalize backslash archive paths & add web dependency resolution (#196)([9b0b4ae](https://github.com/cebarks/quartermaster/commit/9b0b4aec79c6d73370c60a33cb5ff1a2e4499647))
- Show 'Fika ?' badge for unknown compatibility in request search([b4666ea](https://github.com/cebarks/quartermaster/commit/b4666ea71550ab830b2a402e5d812eceed9a2389))
- Match loaded mods by directory name instead of package.json name([0084415](https://github.com/cebarks/quartermaster/commit/0084415bbbe021079885492e1a5e5fccc8ef2c1e))
- Reverse log entry ordering so newest entries appear at bottom([245dbf3](https://github.com/cebarks/quartermaster/commit/245dbf35df582b783c22de593b926e6c0e7c4d64))
- Capture AID from SPT register response for reliable profile linking([1406b5e](https://github.com/cebarks/quartermaster/commit/1406b5e9684cfa9016d61f0813e72f2ffb055250))
- Validate profile AID exists and is unlinked before linking([e86848c](https://github.com/cebarks/quartermaster/commit/e86848c71d84668249c5dbb8745201e6250f1b3a))
- Resolve 5 blocking bugs (profiles, logs, load failures, Fika compat) (#201)([9f29229](https://github.com/cebarks/quartermaster/commit/9f292294b2b0e60beae66f6bc5e480f86507e2fe))
- Return 400 instead of panicking on malformed WebSocket URI([56efcca](https://github.com/cebarks/quartermaster/commit/56efccace2a3b20dc10ed8962a6f6368bab679f9))
- Handle concurrent config removal in client_scale instead of panicking([2da71b2](https://github.com/cebarks/quartermaster/commit/2da71b25a01d5069a0d75ebc1bceddf54dbaf232))
- Don't leave dashboard stuck in 'restarting' state on queue drain error([450a0cf](https://github.com/cebarks/quartermaster/commit/450a0cff322b5d53267bd5eaa446625ff274ddc1))
- Reject symlinks in 7z archives to match ZIP extraction security check([2e5b458](https://github.com/cebarks/quartermaster/commit/2e5b45836ee71e4192aeca9c3a156a5664a35242))
- Resolve 4 production-blocking bugs (#203)([8a2f5d6](https://github.com/cebarks/quartermaster/commit/8a2f5d6035e28fead01f2aac3cc3b1f93fbd64e5))
- Use external_url directly instead of appending internal SPT port([d8e4128](https://github.com/cebarks/quartermaster/commit/d8e41289c415a98f07ab9fc5ef0f4a9b4920436a))
- Setup page shows internal SPT port instead of external URL (#205)([304e3c2](https://github.com/cebarks/quartermaster/commit/304e3c23b4c3f0ead1730f991e5d5bc0bfc136b8))
- Auto-migrate deprecated NarcoNet path formats in config([5530bc1](https://github.com/cebarks/quartermaster/commit/5530bc1a0d9b216bcae473788b894eb6528b3ed1))
- Auto-migrate deprecated NarcoNet path formats in config (#206)([e0856cd](https://github.com/cebarks/quartermaster/commit/e0856cd61edcdea6f5f28cb06854469d5736cd09))
- Quick wins — security, correctness, and template cleanup (#207)([2243dc0](https://github.com/cebarks/quartermaster/commit/2243dc0fcc6b7af1a79c22952d348600b46e6e4d))
- Decompress zlib request bodies before parsing raid events (#208)([b9a3578](https://github.com/cebarks/quartermaster/commit/b9a3578aa7f4907057513e1313caf811e9527105))
- Deduplicate NarcoNet sync paths when mods share a directory (#209)([1fb6bba](https://github.com/cebarks/quartermaster/commit/1fb6bbaa69f6a72a82edef96c21bd59a84fc51eb))
- Normalize BepInEx/plugins case in mod archives (#213)([b7ef100](https://github.com/cebarks/quartermaster/commit/b7ef1001d34212411ebf36d571a3c9089f7594ce))
- Match loaded mods using normalized substring containment (#214)([65cfad4](https://github.com/cebarks/quartermaster/commit/65cfad475eef7f7e2eed2ccc6e0d5a77ab08a5de))
- Include NarcoNet in its own mod sync config (#215)([bd94cc0](https://github.com/cebarks/quartermaster/commit/bd94cc0b51aae4b696301f3d0905044dec0fcd11))
- Include IP addresses as SANs in self-signed TLS certificates (#216)([d8b4c54](https://github.com/cebarks/quartermaster/commit/d8b4c549701c28d1f98b0dfbd35f78ec12c2c076))
- Include NarcoNet in sync and use gameroot-relative paths (#219)([a61bc60](https://github.com/cebarks/quartermaster/commit/a61bc6015dc4b73874e4ae9ab6af9f636572b414))
- Detect proxy rewrite origin dynamically (#220)([8a4a63a](https://github.com/cebarks/quartermaster/commit/8a4a63a7d3cf62243a2bb3ad8593e26ae5cffa9f))
- SVM config key names and editor improvements (#223)([58e3b22](https://github.com/cebarks/quartermaster/commit/58e3b22bfd2e4426b8778c51db9274086558ca25))
- Auto-exclude runtime-generated files from NarcoNet modsync (#224)([154e05f](https://github.com/cebarks/quartermaster/commit/154e05ffc2c50bdc958fd3d90816814897a79b23))
- Seed wine registry keys and pass through GPU devices (#225)([ce7a1cf](https://github.com/cebarks/quartermaster/commit/ce7a1cf67ea6ae6c4033f8e52917f5d6843e57ba))

### CI/CD

- Install mold linker on CI runners([4f66aff](https://github.com/cebarks/quartermaster/commit/4f66affd1771357ca2e2ffd544929e0580390a1e))

### Documentation

- Add setup rework design spec([d3ed01d](https://github.com/cebarks/quartermaster/commit/d3ed01d6d61d639ec1cdd3b53c9aecf7b86bef3e))
- Update setup rework spec with review feedback([a29c9ab](https://github.com/cebarks/quartermaster/commit/a29c9ab0c1bd73545dfcdf9ecf3fcded8b28b1b0))
- Add setup rework implementation plan([24bc51a](https://github.com/cebarks/quartermaster/commit/24bc51a2abc3c27773862c64c4364b17e56d918a))
- Add ModSync integration design spec([418e1eb](https://github.com/cebarks/quartermaster/commit/418e1eba8f097796845f48d7e50686e64b0e45ef))
- Address review feedback on ModSync integration spec([3e70bc0](https://github.com/cebarks/quartermaster/commit/3e70bc08a193d3dacb81e67a55beefc765d66f44))
- Update CLAUDE.md and README for recent features (#85)([9647434](https://github.com/cebarks/quartermaster/commit/9647434e2d9d3e9322c0bec89d9006c14e3747ca))
- Update CLAUDE.md to reflect current codebase (#109)([82584b6](https://github.com/cebarks/quartermaster/commit/82584b694c96d61a453cc455ebe3353490a32089))

### Features

- Add server_transition flag to AppState and ServerStateChanged SSE event([a0d0d96](https://github.com/cebarks/quartermaster/commit/a0d0d969853232fbd6c639d96d1d1b8e0f359ca8))
- Extend ServerHealth with transition and started_at fields([37f35df](https://github.com/cebarks/quartermaster/commit/37f35df26c5765176756e85bc057c8b598cc9654))
- Show intermediate server states and uptime on status page (#66)([c7d0cfb](https://github.com/cebarks/quartermaster/commit/c7d0cfb728a2470e10d8322dcc49e20b24e13bd8))
- Rework setup to bootstrap new servers (#67)([7b0a2bf](https://github.com/cebarks/quartermaster/commit/7b0a2bf9c8fce10b8a3b3b51ec32c2795170e488))
- Wire up server restart during client convergence (#70)([ff5b611](https://github.com/cebarks/quartermaster/commit/ff5b6110b01ef87e2e759f60098b5e4cb95d5aec))
- ModSync integration — auto-manage config.jsonc from installed mod state (#72)([072f515](https://github.com/cebarks/quartermaster/commit/072f515daf4629ab87f55b9bd58512125084b4d3))
- *(cli)* Add stop/start subcommands to quma client (#73)([64600d2](https://github.com/cebarks/quartermaster/commit/64600d2b9373362abb617fd341dbf8b1a5428f33))
- *(cli)* Prompt for Forge API token during setup (#74)([17fb331](https://github.com/cebarks/quartermaster/commit/17fb3315521cbfd067cc9f1fbe143d40cad26266))
- Render ANSI color codes in server log viewer (#75)([c6d4f11](https://github.com/cebarks/quartermaster/commit/c6d4f11da513f576ad089c35f82a99a4b34b1a5e))
- Add git-cliff changelog generation (#76)([b148925](https://github.com/cebarks/quartermaster/commit/b148925f07a49af4e8d381a30bb6be865eb75f9f))
- Enforce in-raid client check during scale-down (#77)([b397423](https://github.com/cebarks/quartermaster/commit/b3974233665d5f5a325e05fbf1c04950baaeaa8d))
- Add container health check configuration (#79)([68cb029](https://github.com/cebarks/quartermaster/commit/68cb0291bd249b6370be4002f70a1249407a7d05))
- Infrastructure mod separation + ModSync auto-installer (#78)([d078671](https://github.com/cebarks/quartermaster/commit/d07867139679a7feeb32b125af14d15a6a8e9491))
- Add player profile viewer (#80)([415a841](https://github.com/cebarks/quartermaster/commit/415a841b381f16155be70ae7c04d7d144a445b83))
- Transparent HTTPS/WSS proxy for SPT server (#83)([109e2bd](https://github.com/cebarks/quartermaster/commit/109e2bd2736eb957b38efe37fb65fda13a4fe9e0))
- Add mod enable/disable toggle (#81)([fdf5b5f](https://github.com/cebarks/quartermaster/commit/fdf5b5fa5db8123bf1d1119becf2f4b2c6b0dfdc))
- Redirect root path to quma dashboard([d1ba7b8](https://github.com/cebarks/quartermaster/commit/d1ba7b8a2ad57c595235b6656b0f1f200ce152e5))
- Redirect root path to quma dashboard (#86)([cd721f5](https://github.com/cebarks/quartermaster/commit/cd721f58c5494a6645ca717cf004305543bbbb19))
- Add container stats display (#41) (#87)([3a9b925](https://github.com/cebarks/quartermaster/commit/3a9b9255f51034438a5cbdc7bb68e975814161c7))
- Add Forge mod search to web install flow (#88)([4031a68](https://github.com/cebarks/quartermaster/commit/4031a68adddd81c892c06927d917aa0ad685e69c))
- Show stash value on player profile cards (#44) (#89)([5e83454](https://github.com/cebarks/quartermaster/commit/5e83454deeb905cc76d5a4f79d0858e602940af2))
- Add raids and raid_kills tables with CRUD operations([c220420](https://github.com/cebarks/quartermaster/commit/c2204200c84733d21a04f68c4bea97fe3f286542))
- Add raid tracker parsing module and SSE event variants([800f1a9](https://github.com/cebarks/quartermaster/commit/800f1a9370448b1a6aea9501f700520dd34da7a2))
- Add raid stats web UI with handlers and templates([0c0a3e9](https://github.com/cebarks/quartermaster/commit/0c0a3e990caca612a8c50f77d58e82d33287c0d9))
- Per-raid stats tracking via proxy interception (#90)([5da518b](https://github.com/cebarks/quartermaster/commit/5da518bae84e5a18b28495522234bc2e99edbd7c))
- Add sort/filter controls to web mod list (#26) (#91)([6a6191f](https://github.com/cebarks/quartermaster/commit/6a6191f55a831bb33fdaf84d37d4edf191ea4301))
- Raid statistics leaderboard (#49) (#95)([a9863b8](https://github.com/cebarks/quartermaster/commit/a9863b826f1d815a8d91ac4ada22e2f5c024e0e9))
- Replace Corter-ModSync with NarcoNet for SPT 4.x (#47) (#98)([33010b9](https://github.com/cebarks/quartermaster/commit/33010b91bdbe1e96aeaf0a5b8beca15e9f466294))
- Read-only stash viewer on profile page (#99)([df72701](https://github.com/cebarks/quartermaster/commit/df72701bba2b15cb3287adbeae8166e38178c41a))
- Add dev environment justfile recipes (#100)([b8ab62f](https://github.com/cebarks/quartermaster/commit/b8ab62fc3e1522ba40211a28ef436c9c42b92c96))
- Add server settings page (#96)([bb8f938](https://github.com/cebarks/quartermaster/commit/bb8f938bb683ee025fd1b035ae513d818d430b7b))
- First-class SVM (Server Value Modifier) support (#101)([b815ab4](https://github.com/cebarks/quartermaster/commit/b815ab4225347df164b9c27b5a42381a341961f1))
- Store compressed profile snapshots for raids (#104)([ca7e4c4](https://github.com/cebarks/quartermaster/commit/ca7e4c4a3845652507c8c1605d2fc2e7c072abca))
- Non-interactive quma setup and real dev-init (#115)([cbd43d7](https://github.com/cebarks/quartermaster/commit/cbd43d76b7073653704c7b977e979aa1c8ed7d9c))
- Reorganize pages — stats, queue tab, username links, admin dropdown (#117)([5a93336](https://github.com/cebarks/quartermaster/commit/5a93336933897ccf0ca26e07a2467d8fa055012f))
- Merge status page into dashboard (#119)([37eba90](https://github.com/cebarks/quartermaster/commit/37eba90033cbb3608636e4194c565ca5c412f80a))
- Stash column sorting, 10s auto-refresh, remove visibility toggle([90c0ce7](https://github.com/cebarks/quartermaster/commit/90c0ce7326e6203a23c943adcb7bd0453b53197d))
- Rewrite headless client management — individual clients, create/delete, per-client config (#121)([4de6b35](https://github.com/cebarks/quartermaster/commit/4de6b35ab27b65c4ccabdd149fa060a4f799232a))
- Mods page fixes and features (#122)([bafa2a0](https://github.com/cebarks/quartermaster/commit/bafa2a0ad7a839cf8df2bed207bf51b3ea3f9ecf))
- SVM config editor — inline Greed tooltips + null preset fix (#127)([b6ebbe8](https://github.com/cebarks/quartermaster/commit/b6ebbe80153979ef6742fbf8d4e517c6d42a11f3))
- *(rbac)* Add roles and role_permissions tables with migration 014([e59a222](https://github.com/cebarks/quartermaster/commit/e59a2220d7548294be1577a0ebb9c0d77968429a))
- *(rbac)* Add Permission enum, Role types, and name validation([dd50fa6](https://github.com/cebarks/quartermaster/commit/dd50fa661d23a4d8e35439b558fb9028f4b643ff))
- *(rbac)* Role & permission DB operations with transactions and admin lock([63cd27b](https://github.com/cebarks/quartermaster/commit/63cd27be546897184bbda5bc61cca7533d852748))
- *(rbac)* Update templates for fine-grained permissions + dynamic role dropdown([d9d8ae5](https://github.com/cebarks/quartermaster/commit/d9d8ae5718692223487d593ec65e04257ef316d9))
- *(rbac)* Admin UI for role management with permission checkboxes([2badd90](https://github.com/cebarks/quartermaster/commit/2badd9094c99d235c02babe80c49eb9dddddc951))
- RBAC permissions — custom roles, 14 fine-grained permissions, admin UI (#128)([95c3504](https://github.com/cebarks/quartermaster/commit/95c3504f4ef12376020597c1ae964051d8af921d))
- *(modsync)* Add ModSyncGroup struct, BTreeMap for groups/overrides, slug validation([e533abf](https://github.com/cebarks/quartermaster/commit/e533abfa37692453986adb713ba1eeceea029d04))
- *(modsync)* Group cascade resolution, for_headless parameter, preview_config API([48c3301](https://github.com/cebarks/quartermaster/commit/48c3301718af5b24123d143247a61752ee7fafa0))
- *(modsync)* Strip mod from groups on uninstall([844903b](https://github.com/cebarks/quartermaster/commit/844903b5175be0eb68ef443f86c89bb9f0bed11b))
- *(modsync)* Tabbed layout with SVM-style tabs, settings partial([f7ce359](https://github.com/cebarks/quartermaster/commit/f7ce35931d0556897dbe067df743924747213e30))
- *(modsync)* Groups tab with CRUD, JSON save, HTMX add-group([4f84855](https://github.com/cebarks/quartermaster/commit/4f84855f2508b81f5a22646ffc0f652f5dd7b5c1))
- *(modsync)* Mods tab with per-mod overrides, effective cascade display([34a180e](https://github.com/cebarks/quartermaster/commit/34a180e406a11cc899436077fe66cd7ce9159f98))
- *(modsync)* Preview tab with player and headless config YAML([db0662c](https://github.com/cebarks/quartermaster/commit/db0662c1016c262a3b74f5320fa7c19e021abf45))
- *(modsync)* Dirty-state guard on tab switch([b6f6fb1](https://github.com/cebarks/quartermaster/commit/b6f6fb136ff917accb07c38c994376f0cd0c5eda))
- Modsync UI — tabbed layout, named groups, per-mod overrides, config preview (#129)([77187b4](https://github.com/cebarks/quartermaster/commit/77187b48d9835c858138d3b4dd6680877f3643de))
- Dev environment improvements — dev-watch and dev-seed (#135)([10f53cc](https://github.com/cebarks/quartermaster/commit/10f53ccdbda63e7118fd78ce3526e5ba1c258e63))
- Mod backup/restore system (#139)([05b41f3](https://github.com/cebarks/quartermaster/commit/05b41f33113da11803223a080a6bfe7d2c045c4a))
- Self-service password change, cleanup, and refactors (#138)([c963808](https://github.com/cebarks/quartermaster/commit/c963808b6c7aafba7dba5625027482e4f9e069bb))
- Headless client fixes and Fika auto-install (#144)([71382e9](https://github.com/cebarks/quartermaster/commit/71382e9f2067fad5e2ecd43e3d1fbe5567fd233c))
- Player bootstrap — join page, scripts, and mod archive (#146)([e817ce0](https://github.com/cebarks/quartermaster/commit/e817ce012d4763b499f42efc79dcc6dc7a3f42ea))
- Container teardown on exit (#145)([71accf4](https://github.com/cebarks/quartermaster/commit/71accf4c08a1d7f76f053ffe71f6860d053f07b2))
- Roll headless client management into settings tab([58cdacc](https://github.com/cebarks/quartermaster/commit/58cdacc739e7d15f35681aab9d96735a866650c7))
- Roll headless client management into settings tab (#147)([3c17cb4](https://github.com/cebarks/quartermaster/commit/3c17cb429780282347a02077094c2f84ed005587))
- Invite links, join page overhaul, bootstrap improvements (#153)([209a94b](https://github.com/cebarks/quartermaster/commit/209a94beca609e1582ee35373eb482406429bc1e))
- Custom headless container image with full lifecycle management (#155)([46a65a2](https://github.com/cebarks/quartermaster/commit/46a65a268439c247a5a991040287d7e03d24ee52))
- Logging overhaul — compact console, per-layer filtering, SQLite log viewer (#171)([647901c](https://github.com/cebarks/quartermaster/commit/647901c7e2a75d2fb3c47f261b9a1efdfa60de5f))
- Add Install button for approved mod requests([58561d4](https://github.com/cebarks/quartermaster/commit/58561d4af580a270e84d1bedc582ff86c97a5ad6))
- Worktree-safe dev recipes for parallel agents (#174)([4eb974c](https://github.com/cebarks/quartermaster/commit/4eb974cf2610932ba2d1e9ac9b3176b95a9fdc59))
- Updates carousel card on mods page (#177)([2120179](https://github.com/cebarks/quartermaster/commit/212017982574936af9f95801631fa637f7bd379b))
- Simplified join flow — web-based profile creation (#182)([3a22673](https://github.com/cebarks/quartermaster/commit/3a22673510336b0cc7a357f5f80763eb4e406f87))
- Align Forge API client with v0 spec (#184)([90d7e74](https://github.com/cebarks/quartermaster/commit/90d7e741ff4b73903ccba47ea9111d644b258e14))
- Add dev-server skill for dev environment lifecycle (#186)([a720322](https://github.com/cebarks/quartermaster/commit/a720322f8cf0e44421f3f823eecdee49c70f7440))
- Use fika-installer and direct SPT server URL in bootstrap scripts (#190)([085adb2](https://github.com/cebarks/quartermaster/commit/085adb2e08b7090d79cfc156b10962f95aa47913))
- Add user and invite deletion to admin panel (#195)([e8d3022](https://github.com/cebarks/quartermaster/commit/e8d30228b1a52dfdd7a0f85abe2eaa94961b31ad))
- Install Fika and NarcoNet via Forge API during setup([f4814ef](https://github.com/cebarks/quartermaster/commit/f4814ef281a684693f6523da6023eee04321726b))
- Install Fika and NarcoNet via Forge API during setup (#197)([09a526a](https://github.com/cebarks/quartermaster/commit/09a526af8400be8f3ed9d26e00def003febae5f1))
- Add setup page template with setup steps and script downloads([c72cd74](https://github.com/cebarks/quartermaster/commit/c72cd745d33c1f6b7b0839fe05e392277e872366))
- Add setup page handler with bootstrap script endpoints([781f1f3](https://github.com/cebarks/quartermaster/commit/781f1f39e2da77712d5f18cec2f1d98e770faead))
- Register setup routes and add Setup link to nav([4dacdaf](https://github.com/cebarks/quartermaster/commit/4dacdafc3a7c30790459ea14335890f75ae00ced))
- Auto-login after registration and redirect to setup page([d43efbe](https://github.com/cebarks/quartermaster/commit/d43efbe3004cece6b4eb129b8b94e80b1a86be63))
- Add post-signup setup page with bootstrap scripts (#202)([8e2870c](https://github.com/cebarks/quartermaster/commit/8e2870cf01de59c8be36fb268d8e320954911b84))
- Add admin profile linking with dropdown of available SPT profiles([49c083d](https://github.com/cebarks/quartermaster/commit/49c083d2cfae5db5193c80db9944b304d64fd797))
- Fully configurable proxy backend URL rewriting (#204)([35b7f50](https://github.com/cebarks/quartermaster/commit/35b7f50ad0b8731ac07a5be33a3018382306d416))
- Sync non-plugin BepInEx files and make default group automatic (#217)([24927d3](https://github.com/cebarks/quartermaster/commit/24927d3ce7943d55de9852f25394f894e971833a))
- Swap headless image to claudeoris/spt-builds (#222)([75ab716](https://github.com/cebarks/quartermaster/commit/75ab7166d8fd54b0771e00c782690aad92c785fb))
- Forge addon support (#226)([b84cbc8](https://github.com/cebarks/quartermaster/commit/b84cbc859a518508f2c066bdeaf1e3df0895a0bd))

### Miscellaneous

- Remove docs (#71)([ca38f57](https://github.com/cebarks/quartermaster/commit/ca38f572b319fe4479bb308236633cf561e0cea9))
- Update dependencies (actix-ws 0.4, rcgen 0.14, sha2 0.11) (#143)([7a11e83](https://github.com/cebarks/quartermaster/commit/7a11e83d1d7d2c82324aa1ba8e628005c2397a32))
- Add git hooks for local CI linting([9285ae0](https://github.com/cebarks/quartermaster/commit/9285ae0aba450f66e8c41bf396620fb31de267e5))
- Add git hooks for local CI linting (#185)([8fac626](https://github.com/cebarks/quartermaster/commit/8fac6261b727b554be346d2dbbe6a46458171613))
- Remove 5 unnecessary direct dependencies (#200)([b62f8c1](https://github.com/cebarks/quartermaster/commit/b62f8c1b7f9c373d72805e0b9b6c02759a157216))
- Bump dependencies to fix anyhow unsoundness advisory (#221)([855b2e2](https://github.com/cebarks/quartermaster/commit/855b2e285fed322675dfbf401f4f8bc1a5ffa871))
- Verify TODO, update docs, and release v0.2.0 (#227)([44a0c3e](https://github.com/cebarks/quartermaster/commit/44a0c3e2996efb509d265f94399ef0e5b84ec310))

### Refactoring

- Review cleanup — type safety, DRY, and code structure (#107)([320191e](https://github.com/cebarks/quartermaster/commit/320191efd160822c2caa0000e074fee75a57def2))
- Replace env override if-chain with `env_override!` macro([c3b03ee](https://github.com/cebarks/quartermaster/commit/c3b03ee80dc2b40bdc1c3a6c24db2e4b3ed0781e))
- Replace env override if-chain with env_override! macro (#108)([fd2e1ea](https://github.com/cebarks/quartermaster/commit/fd2e1ea319ac94f9e88c2913e21922f418df4473))
- Extract require_container helper in server handlers (#110)([f6788be](https://github.com/cebarks/quartermaster/commit/f6788be673002a9451fb5ef75b7637b5817587a5))
- Extract shared mod update logic into ops.rs (#112)([0bbc443](https://github.com/cebarks/quartermaster/commit/0bbc443707bb009d018d1d0d59054a06e67754b0))
- Introduce InstallRequest struct and fix silent error suppression (#113)([0a5c489](https://github.com/cebarks/quartermaster/commit/0a5c48988beec1f2852d940572a89debe23876ac))
- Introduce NavContext to reduce template boilerplate (#114)([feff20c](https://github.com/cebarks/quartermaster/commit/feff20c9764d74a3854806ce5015dd6e95d619b4))
- *(rbac)* Replace Role enum with string-based roles and permission-based guards([277a872](https://github.com/cebarks/quartermaster/commit/277a8724bcfda23d4a2d9747862a683235e03d35))
- Live config via RwLock — fix stale in-memory config after settings saves (#132)([743854b](https://github.com/cebarks/quartermaster/commit/743854b5bab11950cd49c5520f4265d1e6bcd7fb))
- Make bootstrap helpers pub(crate) and accept archive_url param([476d0c3](https://github.com/cebarks/quartermaster/commit/476d0c3409359c180c504ad764d214cbbdc19461))
- Simplify NarcoNet config generation (#211)([ed539f9](https://github.com/cebarks/quartermaster/commit/ed539f9f545c313bfddc02e39fa6afc16f105ff7))

### Testing

- Add DB unit tests and Forge client mock HTTP tests (#19, #20) (#65)([a7baf1a](https://github.com/cebarks/quartermaster/commit/a7baf1a79dca3257bd36a7a4ea12d033075b5f83))
- Add web handler integration tests (#123)([53e8377](https://github.com/cebarks/quartermaster/commit/53e8377bc0676747ae0e44be9901e6b58033dec6))
- *(rbac)* Integration tests, permission string validation, last-admin guard tests([11320bb](https://github.com/cebarks/quartermaster/commit/11320bb62be4b5963b378710e076d84469e0a074))

### Build

- Use mold linker for faster link times on Linux([621a4b1](https://github.com/cebarks/quartermaster/commit/621a4b1de73751cc0549e2c675a8b2311d5119fb))
- Use mold linker for faster link times (#152)([143ace5](https://github.com/cebarks/quartermaster/commit/143ace538bcc609a87533214ae05494b42e109f5))

### Cleanup

- Remove stale #[allow(dead_code)] annotations (#137)([e680b26](https://github.com/cebarks/quartermaster/commit/e680b26f47e1f4479a7778923bd2d33ef2edc8ac))
- Squash 15 migrations into single initial schema (#140)([d377780](https://github.com/cebarks/quartermaster/commit/d377780e732567ce2273c924debc65f4cba80207))
- Remove stale #[allow(dead_code)] annotations, round 2 (#141)([a768740](https://github.com/cebarks/quartermaster/commit/a768740238cb83396f20e1325e7894d01c8daf51))
- Remove docs/superpowers specs from repo (#142)([e396e66](https://github.com/cebarks/quartermaster/commit/e396e66d5510ebd5f9657166d1a6736bd3277d7a))

### Security

- Harden archive extraction against malicious archives (#134)([f6248b8](https://github.com/cebarks/quartermaster/commit/f6248b877bc16778d87f6a19eae09717e017b276))

### Ui

- Move NarcoNet from top nav to admin dropdown([c4a2945](https://github.com/cebarks/quartermaster/commit/c4a2945349f1207142df3b7f8fed2d5e6a53c779))
- Move NarcoNet to admin dropdown (#176)([a3c3d7e](https://github.com/cebarks/quartermaster/commit/a3c3d7e22b4b86a994276aaa20ea8a3666766257))
- Move Server Config to admin dropdown (#179)([1bbe5fc](https://github.com/cebarks/quartermaster/commit/1bbe5fcbbfb025fd8028358daf21279abb73a2d3))
## [0.1.0] - 2026-06-20

### Bug Fixes

- Address code review findings — security, API correctness, schema alignment([98f3fe8](https://github.com/cebarks/quartermaster/commit/98f3fe8ca02b4237db225a152c67addc59c751c2))
- Truncate_str off-by-one — nth(max) not nth(max-1)([24c1d94](https://github.com/cebarks/quartermaster/commit/24c1d94e0ba99d8862ee827b8fe7685bab8987f1))
- Replace unwrap with proper error in apply_single_update([241f7eb](https://github.com/cebarks/quartermaster/commit/241f7eb50420d07a47447caefbc425714f8ae984))
- Add ON DELETE CASCADE to depends_on_mod_id FK, recursive reverse deps([4fb1955](https://github.com/cebarks/quartermaster/commit/4fb195508d78cc484d375595e189f8e262734d22))
- Address review findings — atomic update, error handling, query determinism([314a148](https://github.com/cebarks/quartermaster/commit/314a148e19f60e16ef85870f8df36de081d8f476))
- Reverse dep check in queue drain, error context for apply ops([74073f2](https://github.com/cebarks/quartermaster/commit/74073f222af49410005a2b27224ba298cb9b775e))
- Handle shallow paths and hash errors in integrity check([690685a](https://github.com/cebarks/quartermaster/commit/690685a845012d338833de269ca6e78a7b99c752))
- Stop drain ordering, request timeouts, partial drain error reporting([2672085](https://github.com/cebarks/quartermaster/commit/2672085f0e5ac9857ae53ef3d755083ff8b83620))
- Update SPT directory detection for 4.0.13 Linux layout([c61d385](https://github.com/cebarks/quartermaster/commit/c61d38590000f023e491303ecc7c17ddd9d3f618))
- Update Forge API client for v0 query param format and response shapes([187bece](https://github.com/cebarks/quartermaster/commit/187bece5d50a85d26c2d7f3c1fa7d7a805f24c4d))
- Add should_queue() check to update_all_mods handler([b48bbbd](https://github.com/cebarks/quartermaster/commit/b48bbbdc26adf9684f3effdce7d71e17d26f86e7))
- Final review — add update op to apply_queue, replace unwrap with error returns, clean warnings([06d8625](https://github.com/cebarks/quartermaster/commit/06d8625d849720d2690ce238f061286356645779))
- Eliminate route shadowing by merging scopes, add per-handler admin checks([ae2f268](https://github.com/cebarks/quartermaster/commit/ae2f268f9c4a7045f55b7eb9082db4375cc0186a))
- Rewrite apply_queue with proper error handling and extract-before-delete([531bed8](https://github.com/cebarks/quartermaster/commit/531bed8dd5512186992d280144652c7a2f23f83f))
- Auth handler hardening — password validation, invite race, blocking IO([ff95204](https://github.com/cebarks/quartermaster/commit/ff952047ae9b9743d846f707a7679cc3164bf663))
- Address all review findings — config perms, health dedup, templates, clippy([082ddbf](https://github.com/cebarks/quartermaster/commit/082ddbf5ee914b75af84d5c1f0e2564b3724c738))
- Move assets and /api routes before catch-all auth scope([a322c77](https://github.com/cebarks/quartermaster/commit/a322c77f4606c358c8fd1c01f28369910463120c))
- Remove guarded unwrap and stale doc comment in setup.rs([8440e75](https://github.com/cebarks/quartermaster/commit/8440e75455ec6e32ba0c0babd963aab86bbc0617))
- Invite URL uses localhost when bound to 0.0.0.0, remove duplicate doc comment([6431ec9](https://github.com/cebarks/quartermaster/commit/6431ec9b190b1074bce005e2fd92a10e40c61a80))
- Register_submit now correctly records user_id on invite after creation([b2f27ae](https://github.com/cebarks/quartermaster/commit/b2f27ae23f43e5cdbb35c18daebc8d9f22635f9f))
- Session fixation, path traversal fail-open, missing admin auth on API partials([93bc87d](https://github.com/cebarks/quartermaster/commit/93bc87d7dac8dfb4c62caa164195c867cda7076c))
- Replace naive JSONC comment stripping with json_comments crate([9cbdbcf](https://github.com/cebarks/quartermaster/commit/9cbdbcf14d71e22f61b8ee5b8bb8b577998cc836))
- Eliminate flaky env var test failures with temp-env([ba31945](https://github.com/cebarks/quartermaster/commit/ba319456219dd8d89b4cbdc9a8e121a85fe07639))
- Use temp_env for remaining unsafe env var tests in config and init([03b23ac](https://github.com/cebarks/quartermaster/commit/03b23ac93612184f74afe0063af5fb5405605f2e))
- Add SPT compat warning for explicit version fallback, add load success message([02201b6](https://github.com/cebarks/quartermaster/commit/02201b6f0e9a32645336893a7c84d6e7bffe9972))
- Log podman is_running errors instead of swallowing them([5bfebb4](https://github.com/cebarks/quartermaster/commit/5bfebb42190269102e2c656055a891bf12864507))
- Address review findings — nav hover underline, h1 border in flex containers, toast collapse, queue error detail([7205964](https://github.com/cebarks/quartermaster/commit/7205964d11171b918552135b9dd8a0f47fc481dc))
- Render error pages with styled HTML template([50831b5](https://github.com/cebarks/quartermaster/commit/50831b5b954312dc7e309a3473321a9bec097c63))
- Convert mod handlers to async background tasks([ec205f6](https://github.com/cebarks/quartermaster/commit/ec205f6c8d9324f1281a1a8855375aede0c78a26))
- Address Task 4 review findings([78417ee](https://github.com/cebarks/quartermaster/commit/78417ee8b085e4b6a6ae0d7f57b9c960381813cc))
- Restore tracing middleware and info! log reverted by Task 5([0463238](https://github.com/cebarks/quartermaster/commit/0463238e5b4f47dac27705f91cfd84f424b022d7))
- Show flash errors for server control failures instead of raw errors([39c412f](https://github.com/cebarks/quartermaster/commit/39c412f97926904fb5a661efe7e88960dca4b4fe))
- Address final review findings([1356c8c](https://github.com/cebarks/quartermaster/commit/1356c8c5e9ac88b4d66d4505b890043d5e1b56a5))
- Don't hold DB lock during archive extraction([7f557c7](https://github.com/cebarks/quartermaster/commit/7f557c7b7064581c82f0c6a2db13986187be5778))
- Exclude managed mod dirs from unmanaged mods list([bca6ba1](https://github.com/cebarks/quartermaster/commit/bca6ba1f78b844b8431026c7d18454d888ab6070))
- Address final review findings([732d35b](https://github.com/cebarks/quartermaster/commit/732d35bdcd29ce441dffe46d03bd78e8a35b4751))
- Auth level and cache invalidation ordering in mod list partials([4f82581](https://github.com/cebarks/quartermaster/commit/4f82581bd43823e76e795da6a1a71383d4fe748b))
- SSE extension parent scope, OOB td parsing, and update version verification([4014557](https://github.com/cebarks/quartermaster/commit/4014557c1c30b16d4f28536a5032a2ac2b2d2c48))
- Verify update candidates against SPT version in dashboard badge([1ad1eb6](https://github.com/cebarks/quartermaster/commit/1ad1eb6519a844b4d5307dafd4e1aae40cc95b10))
- Pick newest compatible version instead of oldest from Forge API([f663bb1](https://github.com/cebarks/quartermaster/commit/f663bb1d2bddd82d0e42e931b8eef323455b8ac2))
- Remove unused Cli import from server.rs([c523369](https://github.com/cebarks/quartermaster/commit/c523369c60be7a4ec20362126cc4b0d3e19bd866))
- Server create works without existing SPT install([be6da97](https://github.com/cebarks/quartermaster/commit/be6da975b48b2d210ab7acce5e715d99c69ce707))
- Add logging to auth middleware error paths([fe25eef](https://github.com/cebarks/quartermaster/commit/fe25eef2108ea8e08f6f051d5a102170f7222414))
- Address review findings in auth middleware and login handler([e98bfc6](https://github.com/cebarks/quartermaster/commit/e98bfc664d3c3a3bd442b7f6057c39ed59487e65))
- Timestamp format, flash message, and disabled user check in password reset([bd58ce9](https://github.com/cebarks/quartermaster/commit/bd58ce9a6ebd7a7bbb0c433418bb8894e0e483d9))
- HTMX orphan row, hx-include scope, full reset URL, disabled user check, profile parse logging([d5cd0cf](https://github.com/cebarks/quartermaster/commit/d5cd0cf418902c86261b44435e2612fd683d0cb3))
- Critical bugs from adversarial review([4e4335d](https://github.com/cebarks/quartermaster/commit/4e4335d0937d45e4e98db69c6401d3f4b0011a35))
- Add tag trigger and crates.io publish to release workflow([12634e3](https://github.com/cebarks/quartermaster/commit/12634e3384847894925037f4e7ee28cf443e94b0))
- Installed tab navigation and reject comment field([367d563](https://github.com/cebarks/quartermaster/commit/367d5636428b5cab66db5ed01f6648bb407b7782))
- Move OptionalExtension import to top of requests.rs([560fc90](https://github.com/cebarks/quartermaster/commit/560fc9089a4c3b840ad737fecbd47bad084ee972))
- Critical bugs from adversarial review([2d61af0](https://github.com/cebarks/quartermaster/commit/2d61af00e06de6f11beedc0ab14e203d343ecde1))
- Persist client count to config after web scale operation (#33)([d0df18e](https://github.com/cebarks/quartermaster/commit/d0df18e74b47978ab253afa977de81b3d2de953c))
- Spawn client restarts as independent tasks (#63)([570d04e](https://github.com/cebarks/quartermaster/commit/570d04e6fad89f79257c37fc17ab6ac42761bcaf))
- Filter SPT core files from integrity check (#34)([e2ea890](https://github.com/cebarks/quartermaster/commit/e2ea8909ca40a8013f651987e8cebd048d4c361d))
- Use shared SELinux label for install_dir mount (#35)([e9b9419](https://github.com/cebarks/quartermaster/commit/e9b941919d5d9fdffb52e45f78163b72da4e13f2))
- Unify converging flag on AtomicBool (#36)([6039d8e](https://github.com/cebarks/quartermaster/commit/6039d8eccf4fcffcec6c820687c0428c2d9bd1d1))
- Regenerate cargo-dist release workflow to match config([52630d2](https://github.com/cebarks/quartermaster/commit/52630d28dde283573b9232cdde9fe17f5cd27a3b))
- Persist client scale to config file (#5)([7720e80](https://github.com/cebarks/quartermaster/commit/7720e80b1dc73fb328c92bf3b7969d3243d0023d))
- Correlate CLI status with per-client PROFILE_ID (#38)([1260452](https://github.com/cebarks/quartermaster/commit/12604524c9ee9b1502da83dc618f95cf3d4263c4))
- Assign PROFILE_ID env var to client containers during convergence([2a1217f](https://github.com/cebarks/quartermaster/commit/2a1217fc53e74229a35b3e917247707243deeb83))

### CI/CD

- Add GitHub Actions CI pipeline (fmt, clippy, test, audit)([80db6c8](https://github.com/cebarks/quartermaster/commit/80db6c84fc0f0e3936b2b37192057f0c77bf724b))
- Add cargo-dist release workflow([9435737](https://github.com/cebarks/quartermaster/commit/94357372658a346ee1912b2feb5a07fb20ed28fc))
- Add crates.io publishing to release workflow([986ae25](https://github.com/cebarks/quartermaster/commit/986ae256f9086e32d457bd0677c3bd1e0697f20d))

### Documentation

- Add implementation plan for quartermaster v1([9624a04](https://github.com/cebarks/quartermaster/commit/9624a04f5dd7da801ade5c26a845492ea6bb02ab))
- Add Phase 2 core CLI plan, track superpowers docs in repo([d14386e](https://github.com/cebarks/quartermaster/commit/d14386ee42dee4278b22d8f955dc9212af8c8923))
- Address 10 review findings in Phase 2 plan([bf0a44f](https://github.com/cebarks/quartermaster/commit/bf0a44fc36e140bc714351bb1a4355809ff7a983))
- Add web UI polish design spec([b626d70](https://github.com/cebarks/quartermaster/commit/b626d7056c989349403d501d7e8c19a2d1d50556))
- Address review findings in web UI polish spec([4602d55](https://github.com/cebarks/quartermaster/commit/4602d555e81bfc5074e4058cdead31cc5c761cd7))
- Add web UI polish implementation plan([34e13cd](https://github.com/cebarks/quartermaster/commit/34e13cd6f3b430bb15fca3e4241fcb00cd629edc))
- Add CLAUDE.md with codebase guidance for Claude Code([b8c502a](https://github.com/cebarks/quartermaster/commit/b8c502ade3150bd1d5bfdcbdd76637489d84277e))
- Document QUMA_AUTO_START_SERVER env var([5dbeaae](https://github.com/cebarks/quartermaster/commit/5dbeaae1eac3cb848967354a3ef5b99419a6f9b0))
- CI/CD & release automation design spec([d9de016](https://github.com/cebarks/quartermaster/commit/d9de016fb012c9683b2267b53ab7401d50196f0a))
- CI/CD & release automation implementation plan([d33e3dd](https://github.com/cebarks/quartermaster/commit/d33e3dd6afd693b43d8e6c89d077633d6ffb4303))
- CI/CD & release automation implementation plan([acfb9ba](https://github.com/cebarks/quartermaster/commit/acfb9ba6cf432295e6bf15654140a31defa7f0b8))
- CI/CD & release automation design spec([8e0812b](https://github.com/cebarks/quartermaster/commit/8e0812b3a42a7ab4d048461f09f84cc751d359ee))

### Features

- Phase 1 foundation — project scaffold, config, SPT detection, DB, Forge client, archive handling([2839ccf](https://github.com/cebarks/quartermaster/commit/2839ccf071437383ded98071c38151deeced6272))
- Add init command and shared CLI context([1254433](https://github.com/cebarks/quartermaster/commit/1254433cf8c9b0cab7e43ccaa7a9bee782aab1c5))
- Add install command with dependency resolution and Forge download([feb29df](https://github.com/cebarks/quartermaster/commit/feb29df81197f85ebd5ab48ab26c12ff9ca61e8c))
- Add remove command with reverse dependency checking([650c2b7](https://github.com/cebarks/quartermaster/commit/650c2b7b453bb8b5561e138fa687854f244aadb2))
- Add update command with Forge API update checking([c12a047](https://github.com/cebarks/quartermaster/commit/c12a04761a8bd813d1b848bafea7e17f574c3c7f))
- Add list and check commands for mod status reporting([cd96830](https://github.com/cebarks/quartermaster/commit/cd968303407f7d4772085846f360728d4765aa72))
- Add track command to associate unmanaged mods with Forge entries([c048fd6](https://github.com/cebarks/quartermaster/commit/c048fd64c68189317682d8ccaaac4c9cc29a2b5c))
- Podman integration, SPT server client, and unified server detection([4b96b3f](https://github.com/cebarks/quartermaster/commit/4b96b3f2bd5d1c4e30b775a09ac9087777558d77))
- Change queue system with apply command, queue integration in install/update/remove([952d520](https://github.com/cebarks/quartermaster/commit/952d520a24edd46d0ef584c74ef0a0550f4b4981))
- Health checks and status command with integrity verification and SPT compat check([27a6e3e](https://github.com/cebarks/quartermaster/commit/27a6e3e89a17cb562418c325829e4fba8e6a63ce))
- Server lifecycle commands — start, stop, restart, logs with queue drain([485a4b0](https://github.com/cebarks/quartermaster/commit/485a4b0c2bc2f858e19972b962b5c9ec6e7a9534))
- Add 7z archive support for mod detection and extraction([239298b](https://github.com/cebarks/quartermaster/commit/239298b5df4f3a212d305ec3f4938f18b822c7a0))
- Actix-web server foundation with static assets, base template, and serve command([3892e8f](https://github.com/cebarks/quartermaster/commit/3892e8fd0a1c7d745530d1d59b10493a42be8844))
- Auth system with login, register, logout, session middleware, and rate limiting([14b5bf8](https://github.com/cebarks/quartermaster/commit/14b5bf837e94698d31ad9bfe78c1e8d3957b83f1))
- Dashboard, mod list/detail pages, install/update/remove handlers, HTMX partials([a1c8a5e](https://github.com/cebarks/quartermaster/commit/a1c8a5e3a4871b09eff1aedc81fcd58f6d4d2b64))
- Queue management, server status, and server control pages with HTMX auto-refresh([b94e349](https://github.com/cebarks/quartermaster/commit/b94e349aa05027f1fdb53b7818e52093626f0fc0))
- Add config and invite CLI commands([fab84bb](https://github.com/cebarks/quartermaster/commit/fab84bba25281df5085780b812937f7300769c03))
- Add generate systemd command([e270034](https://github.com/cebarks/quartermaster/commit/e270034a3fd8cf4ac1c18bc3ba51bcb31be5ed69))
- Add setup command with guided Fika setup flow([a312588](https://github.com/cebarks/quartermaster/commit/a312588f765f1fbcd0b2cecf3a8cfc12891b82e6))
- Wire loadedServerMods into health checks([bbe03c6](https://github.com/cebarks/quartermaster/commit/bbe03c67bc9795e446b9366572003cbdf531a7ed))
- Wire explicit version argument for quma install([7078b42](https://github.com/cebarks/quartermaster/commit/7078b427aba6b1d6375db666eba53a920e140b68))
- Add rate limiting on /login and /register([52aae37](https://github.com/cebarks/quartermaster/commit/52aae37e513587bee29ac6d43b696d91df8a88f2))
- Add inline SVG icon macros (Lucide-style, 12 icons)([dbbc6e5](https://github.com/cebarks/quartermaster/commit/dbbc6e541ffdd29e8a2a5f9363dcd06d4f2071ec))
- Add flash message module (set_flash, take_flash, FlashMessage)([5d2ad05](https://github.com/cebarks/quartermaster/commit/5d2ad051beee273d69bb443949b5db0c807a4f2d))
- Wire flash toast notifications through all handlers and templates([b9b94a1](https://github.com/cebarks/quartermaster/commit/b9b94a13fccd615c931de61b1dd78cbc5878931e))
- Dashboard stat row with server status partial, polished empty states([16d84ef](https://github.com/cebarks/quartermaster/commit/16d84ef36b5815eed78bea54b1aa513ee3ba8a46))
- Add CSRF token validation on all POST forms([46640a6](https://github.com/cebarks/quartermaster/commit/46640a66deeb97ba32e9cad58693efd60d659cee))
- Add structured logging with tracing([7dddf49](https://github.com/cebarks/quartermaster/commit/7dddf49621e28efc1d24b6d6fe78c1eb5ef73db0))
- Warn about Fika incompatibility during web mod install([2efe2e1](https://github.com/cebarks/quartermaster/commit/2efe2e1d4187c846946adf4e393fd5351edf6829))
- Async mod install/update with HTMX progress tracking([6e801c9](https://github.com/cebarks/quartermaster/commit/6e801c92bea4a8971c4c599f415d49d7a630bf96))
- Load status page sections in parallel via HTMX([734ee82](https://github.com/cebarks/quartermaster/commit/734ee82b5c27e679d4e56a37983da3b99b60f44b))
- Track runtime-generated mod files separately from archive files([e746995](https://github.com/cebarks/quartermaster/commit/e74699527b516dd0eb7e48b3a3cdb5816a33bb60))
- Show runtime files in separate section on mod detail page([3fd9dc7](https://github.com/cebarks/quartermaster/commit/3fd9dc796dce43adf09bee1a892d029a662f523f))
- Add LoggingConfig structs with defaults, env var overrides, and skip_serializing_if([b9efc9a](https://github.com/cebarks/quartermaster/commit/b9efc9af2c19124c4287b0bb03e30bcff70b32b7))
- Add CLI verbosity flags and log level resolution with priority chain([eaa84ef](https://github.com/cebarks/quartermaster/commit/eaa84ef9214c18fe70fbc7df1b531be79ea85924))
- Broadcast layer, ring buffer, and reload-capable subscriber initialization([44806a1](https://github.com/cebarks/quartermaster/commit/44806a18a61569e0c8f6075729b21b5bb47b9c2f))
- Add structured logging to podman, ops, config, and CLI modules([f8026a2](https://github.com/cebarks/quartermaster/commit/f8026a2ef5ff67ee5b9b340b3ba58792a970bd45))
- Add log API endpoints (JSON + SSE) for app and server logs([b671766](https://github.com/cebarks/quartermaster/commit/b671766c864416bdcfdd8003b9ac815da7657498))
- Add web UI log viewer with tabs, level filter, search, and live tail([3ccf65f](https://github.com/cebarks/quartermaster/commit/3ccf65f084ebb2ba0e48d7933ccfd59599677dc9))
- Add human-readable file size filter and apply to mod detail page([f9608ba](https://github.com/cebarks/quartermaster/commit/f9608baebcf61e32e315c22f7f30a2b2f8e56def))
- Add size column and total footer to installed mods list([4baaae8](https://github.com/cebarks/quartermaster/commit/4baaae8aa0446faccdb430f23444cd3669ab4628))
- Move action buttons above files table and add Forge link([1416add](https://github.com/cebarks/quartermaster/commit/1416adda9407c8498f8c4c768a48a5a97471e09a))
- Add update check interval config and server-side update cache([f19c7eb](https://github.com/cebarks/quartermaster/commit/f19c7eb86504b0a76b00ef687ac565d818bd8c0f))
- Add SSE infrastructure and replace task status polling([5a96ff8](https://github.com/cebarks/quartermaster/commit/5a96ff85bd6798677fa2aebd291f9543b9b12858))
- Add cached update-status endpoint with version badges and disabled buttons([76b337e](https://github.com/cebarks/quartermaster/commit/76b337ed327dee040fe9bdc7eff9e76912d103a6))
- Add SSE-driven mod list auto-refresh and cache invalidation([abdc14f](https://github.com/cebarks/quartermaster/commit/abdc14f4ffbbeeeacc3cb8e9409a5a812bf23f78))
- Show SPT version and Tarkov version on dashboard and mods page([ff29cd4](https://github.com/cebarks/quartermaster/commit/ff29cd499ea0a78b6fd6cb2d54e74b1145adf51f))
- Add pull_image and create_spt_container to PodmanClient([3a8305d](https://github.com/cebarks/quartermaster/commit/3a8305d8bbebe5e9977862333a379cf22ba20db4))
- Add container creation to quma setup flow([d4275f4](https://github.com/cebarks/quartermaster/commit/d4275f434f18703a060955b2fbebe3b8bb96f61e))
- Add quma server create subcommand([b69bc0c](https://github.com/cebarks/quartermaster/commit/b69bc0ca62e9ad8dc1b45411d18ad6c71ba7ff3a))
- Add `just serve` recipe for launching the web UI([c323308](https://github.com/cebarks/quartermaster/commit/c323308c3130a7615d9b048e0666f165effba724))
- Add auto_start_server config option (default true)([72419eb](https://github.com/cebarks/quartermaster/commit/72419eb1ba2561f83c7fd8924d5b8788d8e9ce03))
- Auto-start server container on quma serve([a1ace65](https://github.com/cebarks/quartermaster/commit/a1ace65e9693f0af5a2542930db1d3ba23b3e7e3))
- Auto-start server container on quma serve([65b4243](https://github.com/cebarks/quartermaster/commit/65b424394e40e532732ac32c6eb903f24bc4cad3))
- *(db)* Add Role enum, disabled column, and get_user_by_id([caa1e5a](https://github.com/cebarks/quartermaster/commit/caa1e5ad540b65c75149071270e62fd0a659b773))
- Use Role enum in setup and registration, check disabled on login([d0168fc](https://github.com/cebarks/quartermaster/commit/d0168fc9515b187ae7f1a21f01dc21491d41be6b))
- DB-validated sessions with Role-based auth middleware([4394aae](https://github.com/cebarks/quartermaster/commit/4394aaeb07f389ce5a4fa41bfb4131fbed38e66f))
- Switch all handlers to capability-based auth([90f4d23](https://github.com/cebarks/quartermaster/commit/90f4d238e57249c2b1b9e8c5f1241e2080ee6341))
- Role-conditional template rendering for three-role system([4582e93](https://github.com/cebarks/quartermaster/commit/4582e939257a366e2e16718b532e1f5b28e46bd2))
- Permission model & session overhaul (multi-user sub-project 1)([09dca58](https://github.com/cebarks/quartermaster/commit/09dca58ef7fb882ad02806a4a2cf0568b1fa3ec2))
- Add DB layer for admin user management and shared invite module([541ae4a](https://github.com/cebarks/quartermaster/commit/541ae4a7e1016bd35d687326545f6c5b1d7557bc))
- Add SPT profile stats parsing for admin user panel([c1caa3d](https://github.com/cebarks/quartermaster/commit/c1caa3d60422caad353fb3f0caad392d02a61eb5))
- Session invalidation after password reset([b06b196](https://github.com/cebarks/quartermaster/commit/b06b196d555e0bed35b26cc8066e1b136956858d))
- Add admin panel templates and navigation([85b6ca4](https://github.com/cebarks/quartermaster/commit/85b6ca4c774e4d654a6d7c676d6f4833192f878d))
- Add admin panel handlers and password reset flow([3d6bc75](https://github.com/cebarks/quartermaster/commit/3d6bc755fac34722adb114488abb7b32f50dae07))
- Admin user management UI (sub-project 2)([d302f44](https://github.com/cebarks/quartermaster/commit/d302f448e496b5d6e083a02656e347e321560a85))
- Add ContainerManager backed by bollard for native Podman API([fdca155](https://github.com/cebarks/quartermaster/commit/fdca155160115f758de1c226c9fe5f1687703129))
- Add ClientsConfig for declarative dedicated client management([db51518](https://github.com/cebarks/quartermaster/commit/db515188c6bc85882846d0b95e74affb2ea8fdbe))
- Add Fika headless API client for dedicated client status([394bcad](https://github.com/cebarks/quartermaster/commit/394bcad85a226e6039f915b0419851562a60416a))
- Add ClientSupervisor with health monitoring and auto-restart backoff([bc83e0f](https://github.com/cebarks/quartermaster/commit/bc83e0fce0abeaedc84b5b6688505e97678ac7a1))
- Add convergence engine for declarative client scaling([fdd6b5c](https://github.com/cebarks/quartermaster/commit/fdd6b5cd064256f1c05138f2684c3faf0cf27358))
- Add quma client CLI commands for dedicated client management([d32d8e7](https://github.com/cebarks/quartermaster/commit/d32d8e771935fb484f83ea1de9bc762a2345a778))
- Wire ClientSupervisor into quma serve startup with convergence([618e9ab](https://github.com/cebarks/quartermaster/commit/618e9ab3f4eb5fbb3e55ef81381b442f929d5d78))
- Add /clients web UI with overview table, detail view, and dashboard widget([ee8b096](https://github.com/cebarks/quartermaster/commit/ee8b0963e54fb7a74c9b3bfb634d6f574af36776))
- Fika dedicated client management([aa610ab](https://github.com/cebarks/quartermaster/commit/aa610ab6aa8901eb1435c1cc50e51e196520d57c))
- Mod request & voting database layer (migration 007)([41097d3](https://github.com/cebarks/quartermaster/commit/41097d3c8f7b5e0b31918ab328c213123276f47b))
- Add forge_cache_ttl config option (default 24h)([5a06a9b](https://github.com/cebarks/quartermaster/commit/5a06a9bfae00c7f952df4789140dc23233d4ecfe))
- Mod request web handlers — search, create, vote, resolve([f144e08](https://github.com/cebarks/quartermaster/commit/f144e0829e98d0f72965b9feb76c088c22b5540b))
- Mod request & voting UI templates with HTMX tabs([a6c9360](https://github.com/cebarks/quartermaster/commit/a6c9360289181e770309c9c72111f19ac5ec0cc4))
- CSS styles for mod request cards and voting UI([55de110](https://github.com/cebarks/quartermaster/commit/55de110c42ea7c596b91d52bf4314a2b2e5157e8))
- Mod Request & Voting System (sub-project 3)([acda64a](https://github.com/cebarks/quartermaster/commit/acda64a7da8522b9d26721f1861cc4aaedf1bcb9))

### Miscellaneous

- Suppress clippy too_many_arguments on install_mod_from_archive([96a3724](https://github.com/cebarks/quartermaster/commit/96a3724032d4e147dc4f92b37b12d09e36e2c472))
- Global CSS polish — cards, badges, buttons, typography, new component classes([c4c41df](https://github.com/cebarks/quartermaster/commit/c4c41df9216f73e1399f57799d190ccf9a79fd7c))
- Add icons to nav links and logout button([65dc3c1](https://github.com/cebarks/quartermaster/commit/65dc3c1a70936cca7b52282881c05ae0ecc5daf3))
- Status page hero card with glow dots, 2-column grid, confirm dialogs([76af5ab](https://github.com/cebarks/quartermaster/commit/76af5abb1cba6068728093e4ec0d38fa0787d2d9))
- Mods + queue pages — icons, confirm dialogs, empty states([954b27f](https://github.com/cebarks/quartermaster/commit/954b27fa556afcf7ae02ae30a6dd0aa3cd2fb150))
- Track CLAUDE.md despite global gitignore([f1d9668](https://github.com/cebarks/quartermaster/commit/f1d9668cae74d478b1b22281b4c6f29ee10bc710))
- Add stash value TODO for admin profile cards([ae3da54](https://github.com/cebarks/quartermaster/commit/ae3da5453b073166403ad229a6a8fa75040ef2eb))
- Polish dedicated client feature — tests, clippy, scale endpoint([75eb1fc](https://github.com/cebarks/quartermaster/commit/75eb1fc106631b826d7755a8ecc7515e8b0a475a))
- Add audit and release-dry-run justfile targets([b69004c](https://github.com/cebarks/quartermaster/commit/b69004c2a7160d5062ba0f1d52c3c5e30d69bf35))
- Rename crate to spt-quartermaster([ec0f7f2](https://github.com/cebarks/quartermaster/commit/ec0f7f2f2f72ae63def04aff728c499dc26ed1e8))
- Add crate description and AGPL-3.0 license for crates.io([4e3cc5b](https://github.com/cebarks/quartermaster/commit/4e3cc5bfabf5e781a73ee6af6267664416fad731))
- Migration verification test and remove mod requests from TODO([94d7a14](https://github.com/cebarks/quartermaster/commit/94d7a148fb0e4af5ee2e00afdd06352712389c48))
- Remove accidental .venv symlink([ba240fa](https://github.com/cebarks/quartermaster/commit/ba240fa356ca0f009244ce791de5d641f9d4cb35))
- Update all dependencies to latest versions([a2c82d0](https://github.com/cebarks/quartermaster/commit/a2c82d0d36368314e6a2dbe26d0cb66e8f5ec2ad))
- Resolve Cargo.lock merge conflict([f34c031](https://github.com/cebarks/quartermaster/commit/f34c031952f594fc25bd1ca21103af92dd8a7de0))

### Performance

- Add index on installed_files.mod_id, replace N+1 query with JOIN([d076302](https://github.com/cebarks/quartermaster/commit/d0763026c6ee978cae32d5587e9311017c90194e))

### Refactoring

- Extract shared mod ops (install/update/remove) into src/ops.rs([5823b3d](https://github.com/cebarks/quartermaster/commit/5823b3ddce1c38f0c082e516a82156f4fd3f0103))
- CLI install/update/remove now delegate to shared ops([e1ab8e6](https://github.com/cebarks/quartermaster/commit/e1ab8e64772cdf66e777cc57f1b9d3288394afe4))
- Web handlers delegate to shared ops, fixes update-without-staging bug([ac122a0](https://github.com/cebarks/quartermaster/commit/ac122a0216f7e638c58c79d2792e7aa9d27d68e3))
- Web queue drain uses shared ops with dep resolution and reverse-dep cleanup([a1b79b1](https://github.com/cebarks/quartermaster/commit/a1b79b1524f6797e1ed072170efb6c6c28dbe3a5))
- Unify unmanaged-dir grouping logic between health and common([430a4f6](https://github.com/cebarks/quartermaster/commit/430a4f66cb718a4358f61d81a71e67de5a209ea6))
- Remove unused config_path from CliContext and AppState([2246377](https://github.com/cebarks/quartermaster/commit/2246377609b85cd3a42649cd994c6c96e9993568))
- Migrate all container ops from PodmanClient to bollard-backed ContainerManager([f99a648](https://github.com/cebarks/quartermaster/commit/f99a648f9babbe484cb602bdcdd543e03cd651e8))

### Testing

- Add integration tests for broadcast layer capturing tracing events([2d3957b](https://github.com/cebarks/quartermaster/commit/2d3957bb97db7c2417466a482126a2495a74d71b))
- Add password_changed_at and count_admins edge case tests([224f98c](https://github.com/cebarks/quartermaster/commit/224f98c732245e4767176806239ef63d1caf67fe))
- Add zero-raids edge case test for profile stats([6b0ee2c](https://github.com/cebarks/quartermaster/commit/6b0ee2c43f3fb5b5d9a8cd52bd2caef7e84b7f44))
- Unit tests for mod request handler helpers([5a8a4fc](https://github.com/cebarks/quartermaster/commit/5a8a4fc9f612793d47d9db1755e5dcd94713f4c5))

### Build

- Add release profiles and cargo-dist metadata([0add670](https://github.com/cebarks/quartermaster/commit/0add670b8ff24c97d2ff834e74afbdc2ed520b27))

### Security

- Fix XSS in log viewer by using textContent instead of innerHTML([5069595](https://github.com/cebarks/quartermaster/commit/50695950718066a56026032f8d06dd21f889591e))
<!-- generated by git-cliff -->
