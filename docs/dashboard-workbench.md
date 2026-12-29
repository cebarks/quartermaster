# Dashboard Workbench: visual tour

The Workbench separates **what is installed**, **what players request**, and **what an operator has prepared for review**. Preparing a change is not permission to deploy it.

These screenshots were captured from commit `1b06829`, after integrating main's source-publication safeguards. They use disposable synthetic data—not a real server, player account, mod catalogue, or compatibility recommendation. The discovery example uses a local mocked Forge service; the other views intentionally have no running SPT server or external provider access. Unavailable and blocked states shown below are genuine UI states. Light captures use a 1366×768 desktop viewport; dark captures use 1440×900. Some captures include the full page.

## 1. Role-aware Overview and navigation

Hosts get connection status, runtime controls, review shortcuts, and their own activity in one place. The sidebar groups workspace, play, server, user, and settings destinations by capability rather than advertising inaccessible management pages. The unavailable status below is deliberate demo data, not evidence of a running or stopped managed server.

![Host Overview with server connection, review-work shortcuts and capability-aware navigation](screenshots/workbench/host-overview.png)

## 2. Installed state stays separate from staged intent

Installed opens with the table and filters first. An installed version remains authoritative even when an update or removal is staged: the example shows **Installed 1.4.2** separately from **Staged update → 1.5.0**. Filtering, sorting and group navigation retain native URLs.

Update offers refresh asynchronously for the current installed row. An unavailable provider is not “up to date”; Stage update stays disabled until a current exact offer is known. There is no Apply control in the Installed table. Group membership edits affect organization/distribution, not deployed bytes or staged work.

![Installed table showing installed versions, separate staged targets, filters and unavailable update status](screenshots/workbench/installed.png)

## 3. Discover and pin an exact target

**Discover & stage** opens an on-demand composer. Search by name, enter a mod ID, or paste a supported URL. Mod and version choices work with the keyboard; selecting a version explicitly changes the target label from latest-compatible selection to a pinned version.

This mocked example pins **v1.3.0**, not the newer v1.4.0. **Stage install** only prepares work for later review; no installation was submitted while capturing it. Fixture names and versions are illustrative.

![Discovery composer with an explicit pinned v1.3.0 target and a separate Stage install action](screenshots/workbench/discovery-exact-version.png)

## 4. Requests: decisions, voting and durable phases

Requests are organized into **Pending**, **Needs staging**, **Awaiting installation**, and **History**. Expand Details for rationale, voting, comments, compatibility and permitted decisions. **Approve & stage** prepares the selected target; it does not install it. Awaiting installation means linked staged work still needs Apply.

The selected phase is retained in navigation. Delayed action responses preserve newer drafts/focus; rejected or unconfirmed actions remain visible without replaying the POST. Fulfillment is recorded against the requested target, not just a matching mod name.

![Pending requests with voting, rationale and explicit Approve and stage or Reject controls](screenshots/workbench/requests-review.png)

## 5. Staged Changes: review before deployment

Managers review **Protected** and **Automatic** scopes separately. Each item exposes its installed → target transition and readiness/blocker; provenance and review identity are available in disclosures. Legacy work with unknown artifact or removal evidence remains blocked rather than being guessed or silently applied.

**Unstage** is not the same as Reject. A combined Unstage & reject action identifies its eligible linked request and requires both permissions. Apply requires fresh scope/digest confirmation, CSRF, installation exclusion, and positively verified stopped state for the configured managed server; it never implicitly stops the server or consumes protected work automatically.

The screenshot intentionally shows **Apply unavailable: No managed server is configured**. “Ready for review” describes an item's evidence, not runtime authorization to deploy it.

![Staged Changes showing protected targets, explicit blockers, unstage controls and an unavailable Apply boundary](screenshots/workbench/staged-changes.png)

## 6. Player views stay personal and management-free

A player sees their own latest raid, request progress and setup links without the host's runtime controls or staged-batch navigation. This dark-mode example has no linked SPT profile; the raid and request records are synthetic.

![Dark player Overview with personal progress and requests, without host controls](screenshots/workbench/player-overview-dark.png)

History keeps fulfilled and rejected requests visible. Here the fulfilled entry names the exact historical target; it does not claim that a later staged update has already been installed. Players retain the shared request/voting workflow without gaining review or deployment authority.

![Dark Requests History showing an installed target and a rejected request without management actions](screenshots/workbench/request-history-dark.png)

## Other safety and workflow changes

- **Enable/disable and removal are staged desires.** Removal review names the affected mod/add-on set and dependency order; changed identities, ownership, dependencies or cycles require fresh review. Permission to stage a change does not automatically grant permission to Apply it.
- **Restore is a separate confirmed operation.** Known precommit failures reverse file/SQL changes. Interruption or ambiguous outcomes retain recovery evidence and block cooperating writes/managed starts; explicit Stop remains available. After a successful database commit, publication-seal failure preserves the committed state and unresolved publication fence instead of undoing committed SQL. Follow [Restore recovery](../USAGE.md#restore-recovery), not a blind retry.
- **Publication and claims retain authority.** Reviewed operations forward their prepared installation authority; dirty publication refuses before Apply claims, archive verification or dispatch. Automatic lifecycle work cannot consume review-required changes.
- **Upgrade CLI and daemon together.** Released headless migration 026 is preserved; Workbench migrations are 027–034. Earlier unmerged Workbench database histories are refused, not automatically converted. Follow the [matched offline upgrade and rollback checklist](../README.md#upgrade-recovery-and-rollback-checklist).

The images document interface behavior. They are not a production upgrade/rollback rehearsal, physical crash certification, or live Forge/SPT/Convoy/player-join sign-off.
