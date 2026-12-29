# SQLite maintenance, rollback and recovery

This guidance follows [#416](https://github.com/cebarks/quartermaster/issues/416). It is not authorization to open an affected live database, restart services, or perform a repair.

## Keep the lock fix when rolling back

| Quartermaster release | Descriptor-lifetime fix from [#405](https://github.com/cebarks/quartermaster/pull/405) |
| --- | --- |
| v0.6.0 | **Absent: unsafe rollback target for this failure mode** |
| v0.7.0 | Present |
| v0.7.1 | Present |

The old read-only validator closed raw database descriptors while other SQLite connections remained open in the same process. On Linux, closing any descriptor for an inode can release that process's POSIX locks, including locks held through SQLite's own descriptors. An ordinary peer connection can then close and remove WAL/SHM files that the daemon still uses. See [the descriptor/lock invariant](sqlite-lock-invariants.md) and [SQLite's explanation](https://sqlite.org/howtocorrupt.html#_posix_advisory_locks_canceled_by_a_separate_thread_doing_close_).

The fix retains raw MAIN validation descriptors for process lifetime, including refusal/error paths, and inspects WAL/SHM through metadata rather than raw opens. Restoring matching old binaries and data does **not** make v0.6.0 safe. A rollback must retain this fix and respect data/protocol compatibility; if no compatible fixed target is available, resolve that compatibility problem rather than silently restoring the vulnerable opener.

The fix prevents this mechanism; it does not repair existing damage or retroactively restore a running process's lost locks. The recurrence documented in #416 is not a confirmed v0.7.1 regression. Healthy service/container status and `locks_present=true` are not database-integrity acceptance.

## Close maintenance connections before restart

Python's [`sqlite3.Connection` context manager](https://docs.python.org/3/library/sqlite3.html#sqlite3-connection-context-manager) commits or rolls back a transaction. It **does not close the connection**. A source connection can remain alive after a completed backup and close only after a daemon restart. Closing it at that later point supplies a normal peer-close operation to the vulnerable mechanism.

For an independently authorized helper, register source closure **before** attempting to open the destination, and destination closure before backup:

```python
from contextlib import closing
from pathlib import Path
import sqlite3


def backup_before_restart(source_path, destination_path):
    source_uri = Path(source_path).resolve().as_uri() + "?mode=ro"
    with closing(sqlite3.connect(source_uri, uri=True)) as source:
        with closing(sqlite3.connect(destination_path)) as destination:
            source.backup(destination)
    # Both connections are closed here, including on either acquisition/backup error.
    # Only a successful return may precede any separately authorized restart.
```

This is a resource-lifetime example, not a live-recovery recipe. The escaped, read-only SQLite URI requires an existing source: a typo fails rather than creating an empty source and a misleading backup. Use a private staging destination; a failed/partial destination is **not a usable backup** and must not be published as one. Successful connection closure does not validate the resulting database. Do not use this example to open an unknown or damaged live source before evidence preservation has been agreed.

Closing maintenance connections is necessary lifecycle hardening, **not a substitute for the fixed application**: another legitimate peer can still trigger an unfixed daemon.

## Preserve evidence before selecting remediation

1. Obtain separate maintenance authorization and coordinate the database's users and capture mechanism. **Peer closure, checkpoints, stopping or restarting a process can themselves change the evidence.** There is no universal safe sequence of service commands for every damaged WAL state.
2. Preserve a coordinated, consistent capture of **MAIN and its associated WAL/SHM when present**, together with the version and namespace observations needed to interpret it. Preserve which sidecars were present or absent. Do not mix files from different moments or generations. “Stop everything, then copy MAIN” and serial copies of changing live files are not proof of a consistent capture. Do not assume an ordinary backup of a suspect database is an evidence-preserving capture. If consistency cannot be established with the available facilities, **stop and escalate** rather than inventing a copy procedure.
3. Keep that preserved capture untouched. Analyze a **disposable working copy**, including full integrity checking and assessment of the damaged structures, before selecting a recovery method. Even opening a SQLite connection can update bookkeeping or alter sidecar lifetime; do not analyze the only preserved copy.
4. Do not default to WAL deletion, checkpointing, `VACUUM`, `REINDEX`, or restoring old state. These can change evidence, lose committed data, or fail to address the actual damage. Select remediation only after isolated analysis and explicit approval; retain the original capture.
5. Establish a **verified healthy database baseline under a fixed binary** before concluding recurrence is resolved. Record integrity acceptance separately from the executable/version and current MAIN/SHM lock/namespace checks. Further malformed errors after that baseline require a new investigation, not automatic attribution to the historical opener defect.

Quma's built-in “full” backup copies tracked mods/addons, player profiles and configuration, with a manifest and database metadata record. It does **not** back up `quartermaster.db` and is not a database/WAL/SHM recovery snapshot.

## Disposable backup-peer reproduction

From a source checkout on Linux with readable procfs inode-local lock records:

```sh
python3 scripts/sqlite_backup_lifetime.py
just test-sqlite-guardrails
```

The script accepts no database path or worker mode, ignores Quma data-directory variables, and creates fixed-name files under a fresh private temporary root. It never opens a deployed Quma database. A validated fixture-ownership record binds both spawned workers to that root; this guards accidental/protocol misuse, not hostile Python code executing inside the process.

Each arm completes a real backup, closes the destination and retains the source in a separate process. Both daemon-like holders acquire identical raw MAIN/WAL/SHM descriptors. **Control** retains these until its SQLite connections close; **hazard** deliberately closes them while its SQLite connections remain alive. The control models safe descriptor lifetime, not the exact fixed production opener (which never raw-opens sidecars).

The supervisor verifies a positive MAIN/SHM lock baseline, proves the original source connection/descriptor is still open, and measures hazard lock loss **before** releasing that source to close. It then observes sidecars while the holder is alive. Observation reads existing descriptors' metadata and `/proc/<pid>/fdinfo`, without raw-opening database inodes; no live sidecars are manually deleted.

The JSON reports:

- Actual `python_version` and `sqlite_version`.
- Control locks before/after peer closure and unchanged sidecar identities.
- Both arms' `source_open_before_peer_close` proof and hazard `before_peer_close` lock absence.
- Per-sidecar `unlink` (`observed` / `not_observed`) and `deleted_descriptors` as separate downstream observations.
- `required_checks: "passed"` only after the healthy-control and verified lock-loss checks succeed. Partial lock coverage, unavailable fdinfo, worker failure or an exhausted wait budget fails the check. One 20-second budget covers worker readiness (including backup) and message waits across both arms. **Synchronous `Process.start()` itself cannot be interrupted by this budget**; elapsed launch time is deducted when it returns, so this is not a strict command-wide wall-clock bound. Strict process-creation bounds require external supervision that also accounts for descendants. The tests have independent outer watchdogs and CI has its own job-step timeout. Teardown waits are bounded before root cleanup; an unreaped worker prevents cleanup.

Modern SQLite defenses can change whether downstream unlinking is witnessed. **Lock loss without unlink is a valid required-check result, not “unlink reproduced.”** Absence of an optional symptom is not a CI failure; an observation error is not “not observed.” This model does not demonstrate full page corruption, identify the historical unlink actor, test an exact deployed Rust executable, or establish a healthy production baseline.

The standard-library test suite includes the actual pair, failure-path closure, direct worker-root rejection, strict lock evidence and independently watched timeout/cleanup cases. It runs in the mandatory Linux test job. Existing native tests in [`src/db/lock_regressions.rs`](../src/db/lock_regressions.rs)—`read_only_open_preserves_process_locks`, `hard_link_refusal_preserves_process_locks`, and `read_only_open_keeps_live_wal_against_peer_close`—remain the checks against the production opener and bundled SQLite, not this Python model.
