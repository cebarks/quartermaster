# SQLite descriptor and lock invariants

Quartermaster uses SQLite's Linux POSIX advisory-locking VFS. **Never close or drop a raw descriptor for a database inode in a process that owns live SQLite connections to it. This includes refusal and error paths.**

## Why an ordinary file read can corrupt a database

POSIX record locks belong to a process and inode, not to an individual descriptor. Closing *any* descriptor for that inode cancels that process's locks, including locks acquired through other descriptors and threads. SQLite's Unix VFS defers its own descriptor closes while sibling connections still hold locks, but it cannot track a Rust `std::fs::File` opened outside the VFS.

The database MAIN file and WAL shared-memory (`-shm`) file are separate lock-bearing inodes. Losing either set of locks undermines WAL coordination. A different process can then mistake itself for the final connection and normally checkpoint/unlink sidecars that Quartermaster still uses. New sidecars can establish an incompatible WAL generation against the same MAIN file. Successful SQL commits and a healthy cached view do not rule out this split.

See SQLite's [How To Corrupt An SQLite Database File, section 2.2](https://sqlite.org/howtocorrupt.html#_posix_advisory_locks_canceled_by_a_separate_thread_doing_close_) and the Unix VFS's `unixInodeInfo` deferred-close implementation. Additional SQLite WAL defenses are not a substitute for respecting this invariant.

## Read-only validation

`Database::open_read_only` must inspect the SQLite header before opening SQLite. In particular, an ordinary read-only SQLite open on a WAL-mode database can create missing `-wal` and `-shm` files. Reading MAIN's header bytes 18/19 lets Quartermaster refuse unsupported sidecar states before that happens; opening SQLite first is not equivalent.

The successfully opened raw MAIN descriptor enters a parking guard **before metadata validation**. Every exit parks it in a process-global registry rather than closing it: success, invalid metadata, short/invalid header, missing or unsafe sidecars, SQLite errors, and failed namespace stability checks. Static storage retains parked descriptors until process exit. They must not be closed when an individual `Database` is dropped, because other SQLite connections in the process may still need their locks.

WAL and SHM are never raw-opened. Pre-open `symlink_metadata` snapshots must preserve all previous checks: regular file rather than symlink or special file, one hard link, effective-user ownership, and no group/world write bits. MAIN has the same checks. The parent directory and its no-symlink walk remain validated. Compare MAIN descriptor identity, both sidecar identities, and parent identity against their post-open names after SQLite establishes its read view. Keep the namespace stable for the connection's entire use; pre/post snapshots do not promise protection against arbitrary concurrent namespace replacement.

Native SQLite reader-lock and existing-SHM bookkeeping is allowed. Quma migrations, RBAC synchronization, SQL/schema/payload writes, new sidecars, rollback-journal recovery and immutable MAIN-only reads are not part of this API.

## Resource lifetime and callers

Parking deliberately retains one descriptor per successfully raw-opened MAIN, including calls that later refuse. The current publisher startup readers normally retain two descriptors per daemon startup; offline headless preparation and exclusion-reconciliation commands are the other production callers. Each CLI retains its validation descriptors until that CLI process exits. The registry is **not intrinsically bounded**. Do not move this API into a request loop or repeatedly retry it without a lifetime/resource design review. There is no safe generic “clear registry” operation while SQLite connections remain open.

## Startup diagnostics

Publisher startup checks the current process's MAIN and SHM locks after opening its database connections. It matches existing process descriptors by device/inode and reads their `/proc/self/fdinfo` lock records; metadata inspection does not open or close a database inode. The global `/proc/locks` scan is not an absence oracle: concurrent unrelated lock churn can make it omit a still-held lock. The inode-local view avoids that false alarm without sleeps or retries. A healthy audit logs `locks_present=true`, the database path and `parked_descriptors`. A failed audit logs an error with the path and observed MAIN/SHM lock lists. Missing or unreadable `/proc` data is unverified health, not a reason to panic or abort the service; the diagnostic's result is intentionally non-fatal.

This is an observation, not lock repair or an integrity check. Investigate a missing-lock error before using external SQLite clients against the live database. A healthy event does not establish that previously damaged data is sound. The descriptor total is an operational resource signal, not a parallel-test delta or a hard cap.

## Operator guidance and the Python model

See [SQLite maintenance and recovery](sqlite-recovery.md) for unsafe rollback targets, explicit maintenance-connection closure, consistent evidence preservation and isolated analysis. The disposable Python backup-peer model requires a healthy control and verified pre-peer-close lock loss; downstream unlink observations are separately reported. It is not a replacement for the native production-opener regressions below, an exact deployed-binary test, or an integrity verdict.

## Regression and review checklist

- The primary writer and the production opener must share a process; a normal commit/close peer must be in a different process. Moving the primary writer to the child prevents the opener from canceling its locks and masks this defect.
- Check both the MAIN shared range (`1073741826–1073742335`) and SHM DMS byte (`128`) on their respective inodes for the current PID. An idle WAL holder retains both.
- In kernel POSIX lock records, device major/minor fields are hex; PID and inode are decimal. fdinfo prefixes records with `lock:`. Blocked-lock records are not held locks.
- Prove successful and refused opens retain locks, including an early hard-link metadata refusal. Preserve all existing security and no-sidecar-creation tests.
- Verify live sidecar identities and committed rows across processes, then checkpoint and run a fresh full integrity check. A successful commit alone is not sufficient.
- Never use a process-global parked-descriptor counter delta as a parallel-test oracle. Use per-PID locks and independent temporary databases.
- Do not replace this design with a mutex, another thread, or closing at reader drop: POSIX locks are process-wide, not thread-scoped.

Changing code prevents future lock loss. It does not restore locks already lost by a running daemon or repair existing page damage. Operational remediation requires a separately approved maintenance window and integrity verification.
