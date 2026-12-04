# SQLite lock-safe read-only opening — approved design

## Intent

Prevent a Quartermaster read-only database open from silently releasing SQLite's process-wide POSIX locks and allowing a peer's normal close to unlink a live WAL. The saved investigation reproduced split WAL generations and permanent duplicate-page corruption with the exact deployed opener; its matched ordinary-reader control stayed healthy. Historical unlink actors were not captured.

## Approved approach

Retain the existing Rust/Rusqlite implementation. Immediately wrap every successfully opened raw MAIN descriptor in a guard that parks it in a process-global registry on every exit path. Never close these descriptors during process lifetime. Replace raw WAL/SHM opens with pre-open `symlink_metadata` validation and retain their validated identities for post-open comparison. Keep the header-driven refusal of missing WAL/SHM before SQLite opens: a read-only SQLite connection can otherwise create missing sidecars.

Preserve the public `Database::open_read_only` signature and all existing refusal semantics: parent symlink walk and ownership/mode checks; MAIN and sidecar regular-file, no-symlink, single-link, owner and mode checks; SQLite header and rollback-journal checks; namespace identity checks; native read-only SQLite flags, timeout and schema query. A missing, unsafe or changed namespace must refuse. As before, callers must keep the database namespace stable while the reader is in use; pre/post validation is not a claim of protection against arbitrary concurrent namespace replacement.

A startup diagnostic must verify both the MAIN shared-lock range and the SHM DMS byte on their respective inodes for the daemon PID. Use inode-local `/proc/self/fdinfo` lock records after matching existing descriptors by device/inode via metadata; never open a database inode to audit it. A controlled kernel probe showed global `/proc/locks` scans omit still-held locks under unrelated lock churn. The user selected inode-local evidence rather than a global fast path plus fallback. Missing locks or unavailable `/proc` must produce an actionable error log, never abort startup. Report the parked-descriptor total. The current daemon startup normally parks two descriptors; the registry is not a bounded general-purpose per-request resource. New callers require lifetime/resource review.

## Alternatives considered

- Closing at reader drop, adding a mutex, or moving validation to another thread does not fix process-wide lock cancellation.
- Opening SQLite before header/sidecar validation breaks the no-sidecar-creation contract.
- A separate validation process avoids descriptor retention but adds unnecessary startup/process plumbing for the existing startup-only call sites.

Descriptor parking was selected in the prior plan. The resumption review's corrected test placement, complete sidecar validation, two-inode tripwire, and green-commit policy were explicitly approved before implementation.

## Verification contract

The primary writer and production opener must run in the same process; an independent SQLite peer performs normal commit/close. Prove locks and named sidecar identity survive, committed rows remain coherent across processes, checkpoints succeed and a fresh final full integrity check is `ok`. Observe the actual regressions fail against the original opener before fixing them. Cover refusal paths both during metadata validation and after header/sidecar checks. Keep all existing opener tests unchanged.

The startup tests must capture actual tracing events and exercise `Publisher::start`, not only a helper. Pure parser tests cover active POSIX records, fdinfo's `lock:` prefix and unrelated fdinfo metadata, PID/device/inode matching, blocked records and `EOF`. The full parallel suite must pass with inode-local evidence; do not conceal the global-scan false negative with sleeps, retries or test serialization. A MAIN-only or SHM-only state is unhealthy.

## Scope and operations

Linux only; no new dependencies. Implementation and documentation are authorized. Release, deployment, Mars database access, service/client lifecycle, mount operations and repair are not authorized by this design. The UI-install mutex, headless status, overlay lifecycle, Painter archive normalization and notifier routing are separate defects. Any later Mars maintenance must first verify Fika display isolation, stop SPT before Quma, explicitly handle session-scoped FUSE, and validate a consistent snapshot before restart.
