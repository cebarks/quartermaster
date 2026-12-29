//! Whole-set preflight regressions. All persisted proof comes from real creation.
use super::*;
use crate::headless::{
    exclusions::test_support::creation_intent,
    provisioning::{preparation_probe, worker_probe},
};
use std::{
    fmt::Debug,
    sync::{mpsc, Arc},
    time::{Duration, Instant},
};

const SECOND: &str = "BepInEx/plugins/PublicationSecond.dll";
const CONFLICT: &str = "BepInEx/plugins/Z-LaterConflict.dll";

#[derive(Debug, PartialEq, Eq)]
struct Stage {
    dev: u64,
    ino: u64,
    links: u64,
    bytes: Vec<u8>,
    token: Vec<u8>,
}

#[derive(Debug, PartialEq, Eq)]
struct Pending {
    journal: Vec<u8>,
    receipt: Vec<u8>,
    stages: BTreeMap<PathBuf, Stage>,
}

impl Pending {
    // Fallible observation only: callers release/reap the worker before asserting.
    fn capture(dirs: &QumaDirs) -> anyhow::Result<Self> {
        let journal = std::fs::read(state(dirs, "journal.json"))?;
        let record: Value = serde_json::from_slice(&journal)?;
        let actions = record["preparation_batch"]["actions"]
            .as_array()
            .ok_or_else(|| anyhow::anyhow!("no actual durable creation intent"))?;
        let mut stages = BTreeMap::new();
        for action in actions {
            let relative = action["stage"]
                .as_str()
                .ok_or_else(|| anyhow::anyhow!("no recorded stage"))?;
            let path = dirs.headless_upper(1).join(relative);
            let file = std::fs::File::open(&path)?;
            let metadata = file.metadata()?;
            anyhow::ensure!(
                metadata.file_type().is_file(),
                "stage is not a regular file"
            );
            let mut token = [0u8; 256];
            // Read the actual production-attached token, never manufacture one.
            let size = unsafe {
                libc::fgetxattr(
                    file.as_raw_fd(),
                    TOKEN.as_ptr(),
                    token.as_mut_ptr().cast(),
                    token.len(),
                )
            };
            if size < 0 {
                return Err(std::io::Error::last_os_error().into());
            }
            stages.insert(
                PathBuf::from(relative),
                Stage {
                    dev: metadata.dev(),
                    ino: metadata.ino(),
                    links: metadata.nlink(),
                    bytes: std::fs::read(path)?,
                    token: token[..size as usize].to_vec(),
                },
            );
        }
        Ok(Self {
            journal,
            receipt: std::fs::read(state(dirs, "preparation.json"))?,
            stages,
        })
    }

    fn assert_genuine(&self, dirs: &QumaDirs) {
        use sha2::Digest;
        let record: Value = serde_json::from_slice(&self.journal).unwrap();
        let batch = &record["preparation_batch"];
        assert_eq!(record["version"], 4);
        assert_eq!(batch["version"], 1);
        assert_eq!(batch["phase"], "intent");
        assert_eq!(batch["generation"], record["generation"]);
        assert_eq!(record["materializations"]["files"], serde_json::json!({}));
        let actions = batch["actions"].as_array().unwrap();
        assert_eq!(actions.len(), 2);
        assert_eq!(self.stages.len(), 2);
        assert_eq!(
            actions
                .iter()
                .map(|a| a["path"].as_str().unwrap())
                .collect::<Vec<_>>(),
            vec![REL, SECOND]
        );
        for (action, bytes) in actions.iter().zip([ONE, TWO]) {
            assert_eq!(action["kind"], "install");
            assert_eq!(action["outcome"], "pending");
            let relative = action["stage"].as_str().unwrap();
            let observed = &self.stages[Path::new(relative)];
            assert_eq!(observed.bytes, bytes);
            assert_eq!(observed.links, 1);
            assert_eq!(observed.token.len(), 67);
            assert!(observed.token.starts_with(b"v1:"));
            assert!(
                !dirs
                    .headless_upper(1)
                    .join(action["path"].as_str().unwrap())
                    .exists(),
                "interruption happened after publication"
            );
            for value in [
                serde_json::json!(observed.dev),
                serde_json::json!(observed.ino),
                serde_json::json!(bytes.len()),
                serde_json::json!(format!("{:x}", sha2::Sha256::digest(bytes))),
                serde_json::json!(std::str::from_utf8(&observed.token).unwrap()),
            ] {
                assert!(
                    contains_value(&action["new"], &value),
                    "intent omits actual stage proof {value}"
                );
            }
            assert_eq!(
                action["expected_absent"]["upper"],
                record["generation"]["upper"]
            );
        }
        for (root, field) in [
            (dirs.headless_upper(1), "upper_proof"),
            (dirs.headless_overlay(1), "overlay_proof"),
        ] {
            let token = xattr(&root, GENERATION).unwrap();
            assert_eq!(
                record["generation"][field],
                std::str::from_utf8(&token).unwrap()
            );
        }
    }
}

struct Attempt<T> {
    boundary: T,
    pending: Pending,
    failure: String,
}

/// Own a live executor through the ordered T/P drain. No observer holds a guard.
/// Both the durable-intent and retry pre-apply barriers run in actual Commit workers.
fn held_attempt<T: Debug>(
    f: &test_support::Fixture,
    spt: &Arc<SptClient>,
    entered: mpsc::Receiver<T>,
    release: mpsc::Sender<()>,
    resumed: mpsc::Receiver<bool>,
    inspects: usize,
) -> Attempt<T> {
    let worker = test_support::Fixture {
        dirs: f.dirs.clone(),
        manager: f.manager.clone(),
        db: f.db.clone(),
    };
    let spt = spt.clone();
    let completed = worker_probe::arm(worker_probe::Phase::Commit);
    let (result_tx, result_rx) = mpsc::channel();
    let (shutdown_tx, shutdown_rx) = mpsc::channel();
    let owner = std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let outcome = runtime
            .block_on(async move {
                let transition = crate::server_transition::acquire(&worker.dirs).await?;
                let policy = lifecycle::acquire(&worker.dirs, 1)?;
                let guard = PreparationGuard::from_held(&worker.dirs, 1, transition, policy)?;
                let result = lifecycle::start_locked(
                    &worker.manager,
                    &worker.dirs,
                    &spt,
                    &worker.db,
                    1,
                    guard.clone(),
                )
                .await;
                guard.validate(&worker.dirs, 1)?;
                result
            })
            .map_err(|error| format!("{error:#}"));
        let _ = result_tx.send(outcome.clone());
        let _ = shutdown_rx.recv_timeout(Duration::from_secs(10));
        drop(runtime); // join includes actual blocking workers and all captured leases
        outcome
    });

    let at_worker = entered.recv_timeout(Duration::from_secs(5));
    let paused = matches!(resumed.try_recv(), Err(mpsc::TryRecvError::Empty));
    let pending = Pending::capture(&f.dirs);
    let transition = probe_lease(&f.dirs.root.join(".quma-server-transition.lock"));
    let policy = probe_lease(&f.dirs.root.join("headless-policy/client-1.lock"));
    // Do not assert on captured state until release, live fence, and reaping finish.
    let released = release.send(());
    drop(release);
    let deadline = Instant::now() + Duration::from_secs(5);
    let completed = completed.recv_timeout(deadline.saturating_duration_since(Instant::now()));
    let outcome = result_rx.recv_timeout(deadline.saturating_duration_since(Instant::now()));
    let fence = authority_drain(&f.dirs);
    let drained = match &fence {
        Ok(fence) => fence
            .ready
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .map_err(|e| e.to_string())
            .and_then(|result| result),
        Err(error) => Err(error.to_string()),
    };
    let executor_live = !owner.is_finished();
    let live_trace = std::fs::read_to_string(f.dirs.root.join("docker-requests.log"));
    let fence_released = fence
        .as_ref()
        .is_ok_and(|fence| fence.release.send(()).is_ok());
    let shutdown = shutdown_tx.send(());
    drop(shutdown_tx);
    let reaped = owner.join();
    let fence_reaped = match fence {
        Ok(fence) => fence
            .actor
            .join()
            .map_err(|_| "fence panicked".to_owned())
            .and_then(|result| result.map_err(|error| error.to_string())),
        Err(error) => Err(error.to_string()),
    };
    let resumed = resumed.try_recv();
    let transition_after = probe_lease(&f.dirs.root.join(".quma-server-transition.lock"));
    let policy_after = probe_lease(&f.dirs.root.join("headless-policy/client-1.lock"));
    println!("BATCH_PREFLIGHT boundary={at_worker:?} paused={paused} T={transition:?} P={policy:?} released={released:?} resumed={resumed:?} completed={completed:?} outcome={outcome:?} drained={drained:?} executor_live={executor_live} fence_reaped={fence_reaped:?} trace={live_trace:?}");

    assert!(
        at_worker.is_ok() && paused,
        "missed actual worker barrier; fixture failure, not behavior RED"
    );
    assert!(
        released.is_ok() && matches!(resumed, Ok(true)),
        "barrier expired/disconnected; not behavior RED"
    );
    assert!(
        matches!(transition, Ok(LeaseState::Busy)) && matches!(policy, Ok(LeaseState::Busy)),
        "actual worker did not retain real T/P"
    );
    assert!(
        completed.is_ok() && drained.is_ok() && executor_live,
        "incomplete actual worker/live authority drain; not behavior RED"
    );
    assert!(
        fence_released && fence_reaped.is_ok() && shutdown.is_ok(),
        "fixture cleanup failed"
    );
    assert!(
        matches!(transition_after, Ok(LeaseState::Free))
            && matches!(policy_after, Ok(LeaseState::Free)),
        "reaped attempt leaked T/P"
    );
    let outcome = outcome.expect("lifecycle result not observed");
    assert_eq!(
        reaped.expect("executor owner panicked"),
        outcome,
        "reaped result differs"
    );
    let trace = live_trace.unwrap();
    assert_eq!(
        std::fs::read_to_string(f.dirs.root.join("docker-requests.log")).unwrap(),
        trace,
        "late lifecycle calls after live drain"
    );
    assert_eq!(
        trace.lines().collect::<Vec<_>>(),
        vec!["GET /containers/fika-headless-1/json HTTP/1.1"; inspects],
        "refused attempt must issue exactly zero Start/Stop/create/delete calls"
    );
    Attempt {
        boundary: at_worker.unwrap(),
        pending: pending.expect("cannot capture actual pending intent"),
        failure: outcome.expect_err("attempt unexpectedly reached Start"),
    }
}

async fn interrupted_intent(f: &test_support::Fixture, spt: &Arc<SptClient>) -> Pending {
    // Establish a real old receipt before either new publication exists.
    let guard = test_support::preparation_guard(&f.dirs, 1).unwrap();
    prepare(f, spt, &guard).await;
    drop(guard);
    let prior = std::fs::read(state(&f.dirs, "preparation.json")).unwrap();
    write(&f.dirs.mod_overlay().join(REL), ONE);
    write(&f.dirs.mod_overlay().join(SECOND), TWO);
    let (entered, release, resumed) = creation_intent::arm(&f.dirs, 1);
    let attempt = held_attempt(f, spt, entered, release, resumed, 3);
    assert_eq!(
        attempt.failure,
        creation_intent::INTERRUPTION,
        "did not explicitly interrupt after real durable intent"
    );
    assert_eq!(attempt.pending.receipt, prior);
    assert_eq!(
        Pending::capture(&f.dirs).unwrap(),
        attempt.pending,
        "interruption changed captured intent/stages/receipt"
    );
    attempt.pending.assert_genuine(&f.dirs);
    attempt.pending
}

#[test]
fn owned_materializations_pending_recovery_preflights_later_inventory_conflict() {
    // Break caught: evaluate recovers/cleans an unused exact stage before discovering
    // a mismatching unowned current destination (not a generation or orphan-token refusal).
    test_support::run(
        "headless::exclusions::materialization_tests::batch_preflight::owned_materializations_pending_recovery_preflights_later_inventory_conflict",
        "diagnostic-publication-owned-pending-conflict",
        |f| async move {
            let (http, spt) = test_support::empty_manifest_client().await;
            let spt = Arc::new(spt);
            let preserved = Preserved::seed(&f.dirs);
            let pending = interrupted_intent(&f, &spt).await;
            assert_live_requests(&http, 2).await;
            write(&f.dirs.mod_overlay().join(CONFLICT), b"current published DLL");
            let target = f.dirs.headless_upper(1).join(CONFLICT);
            write(&target, b"operator's incompatible DLL");
            assert_eq!(xattr(&target, TOKEN), None, "must reach later byte classification, not orphan-token refusal");
            let conflict_metadata = std::fs::metadata(&target).unwrap();
            let (entered, release, resumed) = preparation_probe::arm();
            let retry = held_attempt(&f, &spt, entered, release, resumed, 4);
            assert_live_requests(&http, 3).await;
            assert_eq!(retry.boundary.files.keys().map(|p| p.to_str().unwrap()).collect::<Vec<_>>(),
                vec![REL, SECOND, CONFLICT], "retry did not capture the actual later conflicting inventory");
            assert_eq!(retry.pending, pending, "intent changed before retry pre-apply boundary");
            assert_eq!(retry.failure,
                "private client has 1 conflicting published files: [\"BepInEx/plugins/Z-LaterConflict.dll\"]",
                "retry did not reach the intended later destination conflict");
            preserved.assert_unchanged();
            assert_eq!(std::fs::read(&target).unwrap(), b"operator's incompatible DLL");
            let after = std::fs::metadata(&target).unwrap();
            assert_eq!((after.dev(), after.ino()), (conflict_metadata.dev(), conflict_metadata.ino()));
            assert_eq!(xattr(&target, TOKEN), None);
            assert_eq!(std::fs::read(state(&f.dirs, "preparation.json")).unwrap(), pending.receipt);
            assert_eq!(std::fs::read(f.dirs.mod_overlay().join(REL)).unwrap(), ONE);
            assert_eq!(std::fs::read(f.dirs.mod_overlay().join(SECOND)).unwrap(), TWO);
            for (stage, evidence) in &pending.stages {
                // Expected behavioral RED on the frozen implementation: recovery unlinks
                // this positively proven unused stage before the later conflict refusal.
                assert_eq!(std::fs::read(f.dirs.headless_upper(1).join(stage)).ok(), Some(evidence.bytes.clone()),
                    "recovery discarded an exact unused stage before whole-current-inventory refusal");
            }
            assert_eq!(std::fs::read(state(&f.dirs, "journal.json")).unwrap(), pending.journal,
                "conflicting retry mutated durable pending intent");
            assert_eq!(Pending::capture(&f.dirs).unwrap(), pending,
                "conflicting retry changed exact stage identity/token/content or receipt");
        },
    );
}

#[test]
fn owned_materializations_pending_record_rejects_ancestor_descendant_paths_validation_only() {
    // Scope: malformed-record validation only. LayeredFiles cannot expose both a
    // regular file and its descendant. No malformed record is saved or used to mutate.
    test_support::run(
        "headless::exclusions::materialization_tests::batch_preflight::owned_materializations_pending_record_rejects_ancestor_descendant_paths_validation_only",
        "diagnostic-publication-owned-overlap-record",
        |f| async move {
            use crate::headless::exclusions::reconcile::validate_pending_record_only;
            let (http, spt) = test_support::empty_manifest_client().await;
            let spt = Arc::new(spt);
            let preserved = Preserved::seed(&f.dirs);
            let pending = interrupted_intent(&f, &spt).await;
            assert_live_requests(&http, 2).await;
            validate_pending_record_only(&pending.journal).expect("genuine captured intent is invalid");
            let original: Value = serde_json::from_slice(&pending.journal).unwrap();
            let mut adjacent = original.clone();
            adjacent["preparation_batch"]["actions"][0]["path"] = serde_json::json!("BepInEx/plugins/Overlap.dll");
            adjacent["preparation_batch"]["actions"][1]["path"] = serde_json::json!("BepInEx/plugins/Overlap.dll-sibling/Child.dll");
            validate_pending_record_only(&serde_json::to_vec(&adjacent).unwrap())
                .expect("component-disjoint paths must not be rejected by string prefix");
            let mut accepted = Vec::new();
            for (label, first, second) in [
                ("ancestor-first", "BepInEx/plugins/Overlap.dll", "BepInEx/plugins/Overlap.dll/Child.dll"),
                ("descendant-first", "BepInEx/plugins/Overlap.dll/Child.dll", "BepInEx/plugins/Overlap.dll"),
            ] {
                let mut malformed = original.clone();
                // Only logical destination names change in memory. Stage identity,
                // content, tokens and generation remain captured production evidence.
                malformed["preparation_batch"]["actions"][0]["path"] = serde_json::json!(first);
                malformed["preparation_batch"]["actions"][1]["path"] = serde_json::json!(second);
                let result = validate_pending_record_only(&serde_json::to_vec(&malformed).unwrap());
                println!("VALIDATION_ONLY case={label} result={result:?} mutation_authority=false");
                if result.is_ok() { accepted.push(label); }
            }
            assert_eq!(Pending::capture(&f.dirs).unwrap(), pending, "validation-only mutated actual fixture");
            preserved.assert_unchanged();
            assert_no_lifecycle_mutation(&f.dirs, 3);
            assert!(accepted.is_empty(), "validation admitted ancestor/descendant active destinations: {accepted:?}");
        },
    );
}
