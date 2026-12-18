# Experimental immutable headless generations

**Do not enable this on a live installation.** Native host, gameplay and rollback qualification are pending. The default is still the native per-client overlay. Use a matching `quma` CLI and daemon from the same build on a separate, nested candidate installation. In its existing `[headless]` section set `immutable_generations = true`. This is not a migration switch for existing `:O` containers.

A certified generation supplies read-only mod files above a clean game base. Each client has its own writable FUSE upper, work directory, stable runtime bind and Wine prefix. Before its first engine Create, a newly reserved client receives the minimal legacy-compatible Wine `user.reg` required for bootstrap. This applies only to that fresh, recorded private root; an existing, aliased, or replaced prefix is refused and preserved rather than repaired. Missing defaults are seeded privately; existing edits survive preparation. Mods that rewrite their own loadable files may prevent a later launch. If a private shadow is reported, keep the client stopped, preserve its state and review the conflicting path against the original backup. Never delete a marker, reset the overlay, or start the container directly to bypass a refusal.

A running client keeps its selection. Once stopped, even a Manual client can be prepared for the latest publication without being started. Preparation does not restart SPT or drain players. A staged Fika update is not an active release: activation belongs to an authorized stopped and unmounted server transition. Failure to discover a new release does not itself block SPT-only startup. Verification of existing release evidence still runs before remount. Budget space for the clean base, private data, staging, and every generation still pinned by a client or incomplete operation.

## Clean candidate base

The base must contain no files beneath `BepInEx/plugins` or `BepInEx/patchers`, including stock SPT client plugins and patchers. Those stock loadables are supplied by the certified generation from the server publication, not duplicated in the game base. Preserve the candidate's copied state and verify that every required stock file is present with matching bytes in the certified generation before quarantining duplicate base copies. Keep all affected clients stopped and unmounted while preparing the disposable base; do not remove receipts or bypass a refusal. Other required bootstrap files outside these two directories remain in the base.

Passing preflight does not certify the whole game's upstream provenance. A sanitized copy of a modded installation is a runtime-test candidate, not proof of pristine EFT files.

## Upgrade prerequisites

Before opening a pre-026 database, finish any pending addon update with the previous binary and keep a database-safe backup. Legacy pending addon records do not contain the reviewed target constraint. Migration refuses those records rather than guessing the constraint. Do not remove the pending row by hand.

Queued Forge installs retain the reviewed dependency versions. If an installed version changes while the queue waits, review and restage the operation rather than assuming that the new version satisfies the original plan.

## First configuration boot

When Fika generates `BepInEx/config/com.fika.core.cfg`, Quartermaster waits up to 180 seconds for `UDP Port` and a port-mapping setting, plus `Force IP` when configured and `Last Version` when the installed Fika version is known. An empty file or a file missing a requested setting is not enough to stop the configuration boot.

The generated config must contain exactly one port-mapping entry: `Use Port Mapping` (Fika 2.4.6) or `Use UPnP` (older versions). Quartermaster keeps the spelling it finds and sets the value from `headless.use_upnp`. Leave this `false` to disable automatic port mapping. With Fika 2.4.6, `true` allows both UPnP and NAT-PMP.

After stopping the client and unmounting its view, Quartermaster checks the saved settings again. If a requested setting is missing, it leaves the file untouched and does not start the playable boot. Preserve the interrupted attempt for review.

## Operator checks

Run these **only on the authorized candidate**, with the correct installation and rootless endpoint selected. The local commands do not require the Quma daemon, but publication checks need access to the SPT server and container inspection.

- `quma headless status 1` uses authenticated `GET /quma/api/headless/status`. Compare selected and desired generations, revisions, pins and retry reason. `current` describes the recorded selection, not a live integrity test. Older daemons may omit `sync`.
- `quma headless prepare 1 --check --full` checks publication, the desired generation and the client view without applying changes. Generation mode always verifies the payload; `--full` is not needed to opt into hashing. A nonzero exit or `ready: false` is not launch approval. `quma headless reconcile-exclusions 1 --check` uses the same check.
- `quma headless prepare 1` or `quma headless reconcile-exclusions 1` prepares a stopped, owned client. Running or unproven clients are not switched. To resume a reviewed interrupted bootstrap, use `quma headless resume-bootstrap 1 --attempt ATTEMPT` with the exact attempt from the local report. This operation can stop the configuration boot and start the playable boot.
- `quma headless verify-publication WRITE_ID` rechecks an interrupted writer after restoring the expected evidence. It is not a force-clear. An unresolved publication blocks launch.
- `quma headless retire-untracked UNIT_ID --check` previews a previously certified, no-longer-tracked unit. Review its membership before `quma headless retire-untracked UNIT_ID --confirm REVIEW`. The server must already be stopped and unmounted. Changed evidence or tracked files invalidate the review. Preserve quarantine and recertify against a ready server.

If Container Create returned but binding verification was interrupted or refused, newer builds retain the exact returned ID before sealing it. Resume with the recorded attempt as above. For an older unsealed receipt without that ID, an operator may review the exact engine inspection and use `quma headless resume-bootstrap 1 --attempt ATTEMPT --created-id FULL_CONTAINER_ID`. Recovery requires the original request/instance labels, root identities, host mount, image and bind proofs, and a never-started `created` container. A supplied ID cannot replace a different recorded outcome. Recovery neither resolves by name nor creates a container. A reservation that failed before container creation remains unsupported by this recovery path; preserve it rather than clearing its receipt.

## Isolated qualification and rollback

1. Obtain operator approval. Keep the original endpoint, database-safe backup, queue, files, profiles, image IDs, proofs and Wine data intact. Fence players and automatic starts. Use independent clean data and no shared writers. Do not use two socket aliases for the same engine.
2. Record host/kernel, filesystem and mount options, rootless Podman and fuse-overlayfs versions, UID mapping, enforcing SELinux, immutable image digest, user xattrs, directory fsync and same-filesystem exchange/no-replace support. Verify `systemctl --user show-environment` succeeds without recording its contents and `loginctl show-user "$UID" --property=Linger --value` reports `yes`. Verify helper mount visibility from both CLI and daemon, after daemon exit and after last-session logout. Do not change host policy to force a pass.
3. On both endpoints inspect all local managed containers by full ID and cross-inspect every peer ID. Save two private JSON reports with `host_id`, positive numeric `uid`, canonical `socket`, `graphroot`, `runroot`, nonempty `managed_ids` (64 lowercase hex characters each), `local_inspect_ok: true`, and `peer_inspect` mapping each peer ID to `not_found`. Run `python3 scripts/check-headless-isolation.py original.json candidate.json`. It checks supplied evidence, not live endpoints. Stop on any failure, transport error or incomplete inspection. Same-host endpoints require separate rootless users and disjoint storage.
4. On the disposable candidate verify both boots, configuration and profile recovery, a failed and successful canary, and CLI and daemon launch. Run one client on A while another switches to B. Verify in-container reads, unchanged IDs and private state, then release A's last pin and verify B again. Record disk use and retained pins. Require separate authorization for gameplay and logout tests. Mocked tests are not host evidence.
5. For rollback, fence and stop the candidate through its own managed lifecycle; preserve the candidate for diagnosis. Recheck isolation, original container IDs, proofs, profiles and backup before resuming the original endpoint. Rehearse this after both failed and successful trials. Do not point an older binary at the candidate, disable the flag to reinterpret receipts, or copy partial state back. Production cutover is a separate operator decision.
