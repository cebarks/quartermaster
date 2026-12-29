# SQLite Lock-Safe Read-Only Open Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Eliminate read-only validation's raw-descriptor closes so SQLite's POSIX locks, live WAL namespace and committed data survive ordinary cross-process SQLite access.

**Architecture:** Park the raw MAIN validation descriptor for process lifetime on every exit path, including metadata refusals. Validate WAL/SHM with metadata snapshots rather than raw descriptors, preserving every existing predicate and post-open identity check. A non-fatal publisher-startup tripwire audits MAIN and SHM independently.

**Tech Stack:** Existing Linux/Rust 2021 code, rusqlite 0.41.1 with bundled SQLite, libc, parking_lot and tracing. No new dependencies.

**Spec:** `docs/superpowers/specs/2026-12-03-sqlite-lock-safe-readonly-open-design.md`. The external investigation is retained in the Tarkov research artifacts as `2026-12-03_sqlite-corruption-root-cause.md` and its adjacent evidence bundle.

## Global Constraints

- Repository: Quartermaster. Worktree: `~/code/.worktrees/quartermaster/fix/sqlite-lock-safe-readonly-open`; branch: `fix/sqlite-lock-safe-readonly-open`. Never change or commit on main.
- Created from current main `4f01f00a`, one unrelated Fika catalogue fix after the handoff's `e14b1de3`. Database, publisher, dependencies, build recipes and instructions are unchanged; hazardous opener SHA-256 remains `7f3880c49b904f1d59665ffba10fe1fda66aae2ce2ffb20ea5485f46e70ee0db`.
- Before every implementation commit: `just fmt`, `just clippy`, `just check`, and full `cargo test --offline` must pass. Observe RED locally but never commit an intentionally failing test. Run `just lint` before final completion.
- Keep `Database::open_read_only(path: &Path) -> rusqlite::Result<Self>` and the four existing opener tests unchanged. Native SQLite lock/SHM bookkeeping is allowed; Quma SQL/schema/payload writes and new sidecars are not.
- No production database access, deployment, service/client lifecycle or mount changes. Phase 7 remains separately gated. Do not fix the install-time UI mutex or other unrelated defects.
- POSIX locks are process-wide, per inode. MAIN and SHM are different inodes. `/proc/locks` device major/minor are hexadecimal; inode and PID are decimal. Ignore blocked-lock records.
- Do not assert deltas on a process-global descriptor counter: tests run concurrently. Use independent temporary databases and actual per-PID kernel locks.
- A raw MAIN descriptor must enter its parking guard immediately after successful `OpenOptions::open`, before `metadata()` or any other fallible operation. Never raw-open either sidecar.
- Preserve regular-file/no-symlink, nlink==1, effective-UID ownership and mode&0o022==0 validation for MAIN, WAL and SHM. Preserve MAIN, both sidecars and parent identity checks after SQLite establishes its read view.
- Startup diagnostics log and continue on missing locks or `/proc` failure. The registry is observable, not intrinsically bounded; callers remain startup/offline-only.

## Review Focus

1. Metadata/error paths can drop an inode descriptor before an outer guard exists. Task 1 includes both hard-link refusal and missing-SHM lock-retention regressions.
2. Existence-only sidecar checks would weaken the security contract. Task 1 includes symlink, hard-link, writable-mode and non-regular sidecar refusals plus review of ownership and pre/post identity checks.
3. A child-owned primary writer masks the corruption defect. Task 1 keeps the writer/opener in one process and makes only the normal cleanup peer external, with row coherence and final full integrity assertions.
4. A MAIN-only predicate misses lost SHM locks. Tasks 1 and 2 test the distinct inode/range conjunction and its MAIN-only/SHM-only negative cases.
5. Helper-only tests cannot prove startup wiring or log severity. Task 2 captures events from real `Publisher::start` and checks both the successful audit and the missing-lock error diagnostic without making startup fallible.

## File Structure

| File | Responsibility |
|---|---|
| `src/db/mod.rs` | Parking guard/registry and security-preserving opener; test-module registration. |
| `src/db/lock_audit.rs` (new) | Current-process active POSIX lock parser/audit and parser/predicate tests. |
| `src/db/lock_regressions.rs` (new) | Disposable same-process holder/opener and external SQLite-peer regressions. |
| `src/convoy/publisher/service.rs` | Non-fatal startup diagnostic and invocation. |
| `src/convoy/publisher/test_sync.rs` / dedicated test module | Existing publisher fixture and real tracing capture, kept test-only. |
| `docs/sqlite-lock-invariants.md` (new), `AGENTS.md` | Descriptor-close invariant, caller cost and reviewer guidance. |
| `CHANGELOG.md` | Generated unreleased entry. |

## Task 0: Isolated setup and fresh baseline

**Files:** this plan and its spec; commit both with the first green implementation change.

- [x] Create the specified worktree from main and verify its branch/status. The worktree was created at `4f01f00a`; no relevant source changed since the saved handoff.
- [x] Run `cargo test --offline --lib db::` in that worktree. Fresh result on `4f01f00a`: 165 passed, 0 failed, 861 filtered out. Historical result on `e14b1de3`: 165 passed, 0 failed, 858 filtered out.
- [x] Native execution selected after review. The user explicitly approved committing this plan and its short design as two exceptions to the existing `docs/superpowers/` ignore rule; use `git add -f` only for these two named documents. Initialize the execution skill's per-plan ledger; record baseline, approved corrections and any later rulings there.

## Task 1: Lock-safe opener with cross-process proof and preserved safeguards

**Files:** `src/db/mod.rs`, new `src/db/lock_audit.rs`, new `src/db/lock_regressions.rs`, new `docs/sqlite-lock-invariants.md`, `AGENTS.md`, this plan and spec.

**Interfaces:**
- `pub(crate) enum LockKind { Read, Write }` and `pub(crate) struct ProcessLock { kind: LockKind, start: u64, end: u64 }` with comparable/debuggable fields.
- `pub(crate) fn locks_held_on(path: &Path) -> Vec<ProcessLock>` selects active POSIX locks for the current PID and path inode. Empty on absent path or unavailable `/proc`.
- `pub(crate) fn holds_sqlite_locks(path: &Path) -> bool` requires a lock covering MAIN bytes `1073741826..=1073742335` **and** a lock covering byte `128` on the corresponding `-shm` inode. Construct sidecar paths through `OsString`, not UTF-8 assumptions.
- `lock_audit` is initially registered under `#[cfg(test)]` so intermediate production builds have no unused audit API. Task 2 removes that gate when wiring its consumer. Do not add the unused production descriptor counter until Task 2.
- Preserve `Database::open_read_only`; the parking guard and registry stay private.

- [x] **Step 1: Test the audit before implementing it.** In `lock_audit.rs`, write `reports_main_and_shm_for_live_wal_holder`: open a disposable `Database`, perform a committed write, assert both inode audits and `holds_sqlite_locks`; drop it and assert no remaining locks. Observe the missing-implementation failure, then implement the minimal parser. Unit-test representative POSIX READ/WRITE records, foreign PIDs/inodes, hex device fields, blocked `->` records and `EOF`. Test the two-range conjunction with MAIN-only, SHM-only and both-lock inputs. The range comparison must actually use `kind` so production fields do not become dead code.

Run: `cargo test --offline --lib db::lock_audit`
Expected: all audit tests pass. The helper opens only proc metadata/lock views and stats database paths/existing descriptors; it never opens a database inode. Task 1 initially used `/proc/locks`; the approved Task 2 correction below replaces that unreliable global absence oracle with inode-local fdinfo.

- [x] **Step 2: Add real defect regressions before changing the opener.** Add `#[cfg(test)] mod lock_regressions;` and import `super::{lock_audit, Database}` there. Use a primary writer in the test process. External peers use `current_exe`, `--exact db::lock_regressions::sqlite_peer_child --nocapture` and private test env vars; without the env the child fixture is a no-op. Peers use ordinary rusqlite connections, a finite busy timeout, explicit commits and normal close. Capture/validate exit status and output; ensure failures cannot leave a long-lived child behind. Do not use raw database reads in the test process.

Tests and required assertions:

```rust
// read_only_open_preserves_process_locks:
let writer = Database::open(&path).unwrap();
assert!(lock_audit::holds_sqlite_locks(&path));
let reader = Database::open_read_only(&path).unwrap();
assert!(lock_audit::holds_sqlite_locks(&path), "opener released process locks");
drop(reader);
assert!(lock_audit::holds_sqlite_locks(&path));
drop(writer);
```

- `hard_link_refusal_preserves_process_locks`: while the same-process writer is live, add a second hard link to MAIN, assert refusal, and assert both locks remain. This specifically exercises validation *inside* the raw-open helper.
- `missing_shm_refusal_preserves_main_lock`: unlink only the disposable fixture's SHM name, assert MAIN's lock exists, assert refusal and no SHM creation, and assert MAIN's lock still exists. Do not require SHM-path audit after its name was intentionally removed.
- `read_only_open_keeps_live_wal_against_peer_close`: create a small probe table, retain the parent writer and production reader, and run an ordinary external writer commit/close. Assert named WAL/SHM identities remain unchanged. Assert the parent sees the peer's committed row, write another parent row, and have another independent peer verify all committed rows and add its own. Assert both parent connections see the exact expected IDs, run a checkpoint with no busy result, close parent connections, and assert a fresh full `PRAGMA integrity_check` is `ok` with the exact rows still present. Successful commits alone are not a coherence oracle.

Run each new lock-retention/corruption regression individually against the original opener. Expected: actual assertion failures after their healthy preconditions pass, demonstrating lost locks or missing/replaced live sidecars. Save complete RED outputs in the execution workspace. Fix any fixture/import error before accepting RED. Do not commit yet.

- [x] **Step 3: Pin existing security behavior.** Add refusal coverage for symlinked, multiply-linked, group/world-writable and non-regular WAL/SHM paths, using only disposable fixtures and metadata/rename/link operations. Existing behavior-preservation tests may already pass before the fix; record that honestly. Review the owner predicate directly if changing file ownership is unavailable without privilege. Leave the four existing opener tests unmodified.

- [x] **Step 4: Implement descriptor parking and metadata snapshots.** Add a process-global `OnceLock<parking_lot::Mutex<Vec<std::fs::File>>>` and an Option-backed guard that parks on Drop. Wrap immediately after successful raw MAIN open. Preserve the existing parent walk, directory checks, header read/magic and journal refusal. For WAL, lstat and validate BOTH sidecars before SQLite opens; for non-WAL, refuse either sidecar. Retain validated sidecar metadata and compare each pre-open dev/ino against post-open lstat, alongside MAIN descriptor-vs-path and parent identity checks. Preserve SQLite flags, timeout and schema query. No raw sidecar opens; no `close`, `forget`, unsafe lifetime workaround or close-on-Database-drop. Explain the invariant and stable-namespace assumption in the opener doc comment.

Run: `cargo test --offline --lib db::`
Expected: all new and existing database tests pass. In particular all four original opener tests remain byte-for-byte unchanged. Save GREEN results for every previously failing regression.

- [x] **Step 5: Verify descriptor lifetime at syscall level.** Run the new success/refusal regression tests under `strace -f -yy -e trace=openat,close,fcntl`. Correlate process, descriptor and inode: the raw validation descriptor must not close while live SQLite connections hold that inode. SQLite-managed deferred cleanup at connection shutdown is allowed. Save traces in the execution workspace; do not open production databases.

- [x] **Step 6: Document, gate and commit the working fix.** Write `docs/sqlite-lock-invariants.md`: POSIX close semantics, SQLite's deferred-close limitation, the parking design and resource cost, error-path rule, metadata/security contract, and the measured read-only sidecar-creation behavior. Cite SQLite's `howtocorrupt.html` section 2.2. Add one pointer under `AGENTS.md`'s `src/db/` bullet. Run every global pre-commit gate, then commit the fix, tests, plan/spec and invariant docs together. No red test commit and no unused production audit/counter API.

## Task 2: Observable, non-fatal startup tripwire

**Files:** `src/db/mod.rs`, `src/db/lock_audit.rs`, `src/convoy/publisher/service.rs`, appropriate publisher test module, `CHANGELOG.md`.

**Interfaces:**
- Consume Task 1's `locks_held_on` and corrected `holds_sqlite_locks`; remove `lock_audit`'s test-only module gate when production uses it.
- Approved execution correction: under full-suite load the global `/proc/locks` reader falsely omitted held locks. An independent disposable probe observed three omissions in 188 scans while fdinfo retained both locks. The user selected inode-local `/proc/self/fdinfo` as the sole audit source: enumerate existing process descriptors, stat their device/inode, and parse matching fdinfo `lock:` records. Do not open or close a database inode, add sleeps/retries, or serialize tests to hide this issue.
- Introduce `pub(crate) fn parked_descriptor_count() -> usize` together with its production consumer, not in an earlier commit.
- `fn warn_if_locks_missing(db_path: &Path) -> bool`: return whether both expected inode locks were found; log error with path and observed MAIN/SHM lock lists on false, success with path and descriptor total on true. Never propagate a diagnostic failure into startup.

- [x] **Step 1: Test diagnostic behavior before implementation.** The later full-suite healthy-holder failure is a real regression in the original audit source; add an fdinfo-prefix/metadata parser test and observe its RED before changing the reader, then rerun audit, publisher and full parallel suites with the inode-local source. With a scoped test-only tracing subscriber/event sink, assert a live WAL holder is healthy and a closed/absent database is unhealthy without panic. Check error level, database path and observed lock information; check the success event includes the descriptor total. Cover MAIN-only/SHM-only predicate negatives in the audit tests. Observe the missing behavior, implement the helper, and rerun to GREEN.

- [x] **Step 2: Prove the real startup wiring.** Reuse `test_sync::Fixture::publisher()` (it invokes `Publisher::start`) and scoped tracing capture on the synchronous start thread. Assert a successful startup audit event identifies the fixture database and healthy locks. Before inserting the call, observe this startup-level test fail because the event is missing; then call the helper after the startup database opens and observe GREEN. Helper-only tests are insufficient. Capture error diagnostics independently without requiring a production failpoint, and verify the startup call's bool is deliberately ignored. No test-only hooks inside production types.

Run: `cargo test --offline --lib convoy::publisher`
Expected: new startup/logging tests and existing publisher suite pass. Save the observed wiring RED and GREEN outputs.

- [x] **Step 3: Final gates and changelog.** Run `just fmt`, `just clippy`, `just check`, full `cargo test --offline`, and `just lint`. Generate `CHANGELOG.md` via `just changelog` and inspect the diff so unrelated new-main release notes are preserved. If the generated entry requires the feature commit to exist, run it after Task 1 and before this commit. Run the documentation audit skill. Commit the tripwire, tests and changelog as one green slice.

- [x] **Step 4: Independent whole-branch review and handoff.** Review the full branch against the spec, recorded RED/GREEN evidence, existing security checks and Review Focus. Address confirmed important findings with tests and rerun the full gates. Record commit IDs, full-suite result and saved trace paths. Do not merge, push, release or deploy as part of this authorization. Leave the fix branch/worktree ready for the user's integration decision.

## Completion record

- Implementation commits: `74871e8f` (lock-safe opener) and `b4b619e1` (startup tripwire and inode-local audit). The original exclusion/opener test module remains byte-identical to base `4f01f00a`.
- Fresh final `just fmt`, `just clippy`, `just check`, `cargo test --offline` and `just lint` passed. Full suite: **2,248 passed, 0 failed, 11 ignored across 28 targets**. Targeted database/publisher suites: 176/0 and 16/0. No new warning messages versus the first slice.
- Independent fresh-context whole-branch review of `4f01f00a..b4b619e1`: no Critical, Important or Minor findings. All five source hashes still match the verified/reviewed source; this closure changes documentation only.
- Saved evidence: `.superpowers/sdd/2026-12-03-sqlite-lock-safe-readonly-open/`. Complete review: `final-review.md`; final gates: `final-*.log` and `final-verified-summary.json`; corrected-source summary: `task2-verified-summary.json`; parking/audit syscall traces: `fdinfo-*.strace`. Actual RED/GREEN logs and the kernel probe remain alongside them. The ignored evidence workspace is retained for inspection rather than destroyed.
- Branch and worktree retained for integration. No production database, service/client lifecycle, mount, merge, push, release or deployment operation was performed. Phase 7 remains separately authorized.

## Phase 7: Release and Mars remediation — NOT AUTHORIZED

A source fix neither repairs locks already lost by a running daemon nor repairs existing page damage. Obtain explicit maintenance approval first. Re-verify current Fika display isolation. Stop SPT before Quma and explicitly unmount session-scoped FUSE, verifying `/proc/self/mountinfo`. Only after the daemon is stopped, take a SQLite-native consistent snapshot and run full integrity checking before restart. Verify the deployed executable hash, MAIN+SHM locks and fdinfo after restart, followed by SPT/mod/TLS/client health and a monitored no-malformed interval. Release verification must exercise the actual built/released executable against disposable data; the saved investigation probe embeds the OLD opener and cannot validate a new executable unchanged. Keep every production step conditional on fresh state and separate approval.
