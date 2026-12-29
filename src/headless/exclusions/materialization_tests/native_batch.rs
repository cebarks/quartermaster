//! A native exclusion batch must not repeatedly serialize unrelated owned DLLs.

mod union_preflight;
use super::*;
use crate::headless::exclusions::{reconcile, ReconcileReport};

const OWNED_COUNT: usize = 32;
const EXCLUDED: [&str; 2] = [
    "BepInEx/plugins/BoundExcludedA.dll",
    "BepInEx/plugins/BoundExcludedB.dll",
];
const PUBLISHED: &[u8] = b"published";

/// Observe only the actual save serializer; never serialize a diagnostic copy.
/// The directory handle pins the selected root/client namespace across workers.
pub(in crate::headless::exclusions) mod persistence {
    use cap_std::fs::{Dir, MetadataExt};
    use std::{collections::BTreeMap, path::Path, sync::Mutex};

    #[derive(Clone, Debug, Default)]
    pub(super) struct Counts {
        pub attempts: usize,
        pub lengths: Vec<usize>,
        pub durable: usize,
    }

    impl Counts {
        pub fn bytes(&self) -> usize {
            self.lengths.iter().sum()
        }
    }

    static WATCHED: Mutex<BTreeMap<(u64, u64), Counts>> = Mutex::new(BTreeMap::new());

    fn key(dir: &Dir) -> (u64, u64) {
        let metadata = dir.dir_metadata().unwrap();
        (metadata.dev(), metadata.ino())
    }

    pub(super) struct Observer {
        dir: Dir,
    }

    impl Observer {
        pub fn new(path: &Path) -> Self {
            let dir = Dir::open_ambient_dir(path, cap_std::ambient_authority()).unwrap();
            assert!(WATCHED
                .lock()
                .unwrap()
                .insert(key(&dir), Counts::default())
                .is_none());
            Self { dir }
        }

        pub fn take(&self) -> Counts {
            std::mem::take(WATCHED.lock().unwrap().get_mut(&key(&self.dir)).unwrap())
        }
    }

    impl Drop for Observer {
        fn drop(&mut self) {
            WATCHED.lock().unwrap().remove(&key(&self.dir));
        }
    }

    pub(in crate::headless::exclusions) fn serializing(dir: &Dir) {
        if let Some(counts) = WATCHED.lock().unwrap().get_mut(&key(dir)) {
            counts.attempts += 1;
        }
    }

    pub(in crate::headless::exclusions) fn serialized(dir: &Dir, bytes: usize) {
        if let Some(counts) = WATCHED.lock().unwrap().get_mut(&key(dir)) {
            counts.lengths.push(bytes);
        }
    }

    pub(in crate::headless::exclusions) fn durable(dir: &Dir) {
        if let Some(counts) = WATCHED.lock().unwrap().get_mut(&key(dir)) {
            counts.durable += 1;
        }
    }
}

fn group(f: &test_support::Fixture, members: &[i64], excluded: bool) {
    f.db.lock()
        .save_groups_atomic(&[(
            "Bounded native batch".into(),
            "bounded-native-batch".into(),
            "optional".into(),
            excluded,
            members.to_vec(),
        )])
        .unwrap();
}

async fn apply(
    f: &test_support::Fixture,
    guard: &PreparationGuard,
    observer: &persistence::Observer,
    expected: &[&str],
    kind: &str,
) -> (persistence::Counts, usize) {
    let before = std::fs::metadata(state(&f.dirs, "journal.json"))
        .unwrap()
        .len() as usize;
    let empty = observer.take();
    assert_eq!(empty.attempts, 0, "unmeasured save between native batches");
    let policy = PolicySnapshot::load(&f.db.lock()).unwrap();
    let report = runtime::reconcile_stopped_exclusions(
        &f.manager, &f.dirs, policy, 1, guard.clone(),
    ).await.expect("native reconciliation must succeed; mount/visibility/cleanup denial is NOT a persistence RED");
    let counts = observer.take();
    assert_actions(&report, expected, kind);
    let after = std::fs::metadata(state(&f.dirs, "journal.json"))
        .unwrap()
        .len() as usize;
    assert_eq!(
        counts.attempts,
        counts.lengths.len(),
        "serialization failed"
    );
    assert_eq!(
        counts.attempts, counts.durable,
        "save did not reach directory sync"
    );
    if expected.is_empty() {
        assert_eq!(
            counts.attempts, 0,
            "no-op serialized the full owned journal"
        );
        assert_eq!(counts.bytes(), 0, "no-op persisted owned-map bytes");
        assert_eq!(before, after);
    } else {
        assert!(
            counts.attempts >= 2,
            "observer missed durable intent/completion saves"
        );
        assert_eq!(
            counts.lengths.last(),
            Some(&after),
            "observer missed final persisted snapshot"
        );
        // Every full snapshot contains at least these independently known SHA/token
        // bytes. This distinguishes full-journal bytes from tiny progress records.
        assert!(counts.lengths.iter().all(|n| *n >= OWNED_COUNT * (64 + 67)));
    }
    (counts, before.max(after))
}

fn assert_actions(report: &ReconcileReport, expected: &[&str], kind: &str) {
    assert!(!report.check_only);
    assert_eq!(report.client, 1);
    assert_eq!(report.changed, expected.len());
    assert_eq!(
        report
            .actions
            .iter()
            .filter(|a| a.outcome == kind)
            .map(|a| a.path.to_str().unwrap())
            .collect::<Vec<_>>(),
        expected,
        "did not reach the requested successful native actions: {report:?}",
    );
}

fn assert_exclusions(f: &test_support::Fixture, paths: &[&str], hidden: bool) {
    let j = journal(&f.dirs);
    let hash = format!("{:032x}", xxhash_rust::xxh3::xxh3_128(PUBLISHED));
    for path in paths {
        let entry = &j["entries"][*path];
        assert_eq!(entry["phase"], if hidden { "hidden" } else { "included" });
        assert_eq!(entry["original_hash"], hash);
        assert_eq!(
            std::fs::read(state(&f.dirs, "quarantine").join(path).join(&hash)).unwrap(),
            PUBLISHED
        );
        if hidden {
            let mask = std::fs::symlink_metadata(f.dirs.headless_upper(1).join(path)).unwrap();
            assert_eq!(entry["mask"]["dev"], mask.dev());
            assert_eq!(entry["mask"]["ino"], mask.ino());
        } else {
            assert!(entry["mask"].is_null());
            assert_eq!(entry["restored_hash"], hash);
            assert_eq!(
                std::fs::read(f.dirs.headless_upper(1).join(path)).unwrap(),
                PUBLISHED
            );
        }
        assert_eq!(
            std::fs::read(f.dirs.headless_base.join(path)).unwrap(),
            PUBLISHED
        );
        assert_eq!(
            std::fs::read(f.dirs.mod_overlay().join(path)).unwrap(),
            PUBLISHED
        );
    }
}

#[test]
fn owned_materializations_v4_exclusion_persistence_is_bounded() {
    // Break caught: v4 keeps saving the entire owned map twice PER native action.
    test_support::run(
        "headless::exclusions::materialization_tests::native_batch::owned_materializations_v4_exclusion_persistence_is_bounded",
        "diagnostic-publication-owned-native-batch-bound",
        |f| async move {
            let (http, spt) = test_support::empty_manifest_client().await;
            let preserved = Preserved::seed(&f.dirs);
            let owned: Vec<_> = (0..OWNED_COUNT)
                .map(|n| format!("BepInEx/plugins/BoundOwned{n:02}.dll"))
                .collect();
            for path in &owned {
                assert!(!f.dirs.headless_upper(1).join(path).exists());
                write(&f.dirs.mod_overlay().join(path), ONE);
            }
            let transition = crate::server_transition::acquire(&f.dirs).await.unwrap();
            transition.validate(&f.dirs).unwrap();
            let policy_guard = lifecycle::acquire(&f.dirs, 1).unwrap();
            let guard = PreparationGuard::from_held(&f.dirs, 1, transition, policy_guard).unwrap();
            prepare(&f, &spt, &guard).await;
            assert_live_requests(&http, 1).await;
            for path in &owned {
                assert_owned_path(&f.dirs, path, ONE);
            }
            let bound = journal(&f.dirs);
            assert_eq!(bound["materializations"]["files"].as_object().unwrap().len(), OWNED_COUNT);

            // Separate existing exclusion authority, never minted OwnedPayloads/masks.
            let mut ids = Vec::new();
            for (n, path) in EXCLUDED.iter().enumerate() {
                for root in [f.dirs.mod_overlay(), f.dirs.headless_base.clone(), f.dirs.headless_upper(1)] {
                    write(&root.join(path), PUBLISHED);
                }
                let db = f.db.lock();
                let id = db.insert_mod(None, None, &format!("Bound excluded {n}"), None, "1", "local", None, None).unwrap();
                let hash = format!("{:032x}", xxhash_rust::xxh3::xxh3_128(PUBLISHED));
                db.insert_file(id, path, Some(&hash), Some(9)).unwrap();
                ids.push(id);
            }
            let observer = persistence::Observer::new(&state(&f.dirs, ""));
            // Independent root/client scope must not accumulate this client's saves.
            let other = tempfile::tempdir().unwrap();
            let other_client = other.path().join("headless-policy/client-2");
            std::fs::create_dir_all(&other_client).unwrap();
            let unrelated = persistence::Observer::new(&other_client);

            // One-action controls also establish genuine native exclusion history.
            group(&f, &ids[..1], true);
            let single_hide = apply(&f, &guard, &observer, &EXCLUDED[..1], "hide").await;
            assert_exclusions(&f, &EXCLUDED[..1], true);
            group(&f, &ids, false);
            let single_restore = apply(&f, &guard, &observer, &EXCLUDED[..1], "restore-current").await;
            assert_exclusions(&f, &EXCLUDED[..1], false);

            group(&f, &ids, true);
            let hide = apply(&f, &guard, &observer, &EXCLUDED, "hide").await;
            assert_exclusions(&f, &EXCLUDED, true);
            apply(&f, &guard, &observer, &[], "hide").await;
            group(&f, &ids, false);
            let restore = apply(&f, &guard, &observer, &EXCLUDED, "restore-current").await;
            assert_exclusions(&f, &EXCLUDED, false);
            apply(&f, &guard, &observer, &[], "restore-current").await;

            let unrelated_counts = unrelated.take();
            assert_eq!(unrelated_counts.attempts, 0, "observer leaked across root/client scope");
            assert_eq!(unrelated_counts.bytes(), 0);
            assert_eq!(unrelated_counts.durable, 0);
            assert_live_requests(&http, 1).await;
            guard.validate(&f.dirs, 1).unwrap();
            let after = journal(&f.dirs);
            assert_eq!(after["generation"], bound["generation"]);
            assert_eq!(after["materializations"], bound["materializations"]);
            for path in &owned {
                assert_owned_path(&f.dirs, path, ONE);
            }
            preserved.assert_unchanged();
            let checked = reconcile::check_private_overlay(&f.dirs, &PolicySnapshot::load(&f.db.lock()).unwrap(), 1).unwrap();
            assert_eq!(checked.changed, 0);
            assert_eq!(observer.take().attempts, 0, "read-only check saved the journal");

            // Run BOTH successful native batches and controls before any bound RED.
            let measurements = [
                ("single-hide", 1, single_hide),
                ("single-restore", 1, single_restore),
                ("hide", 2, hide),
                ("restore", 2, restore),
            ];
            for (phase, actions, (counts, endpoint_bytes)) in &measurements {
                // Three endpoint-sized snapshots plus bounded batch/action-proof
                // overhead; never a budget multiplied by the number of full saves.
                let byte_limit = 3 * endpoint_bytes + 4096 + 1024 * actions;
                println!("NATIVE_BATCH_BOUND phase={phase} owned={OWNED_COUNT} actions={actions} serializations={} durable={} bytes={} endpoint_bytes={endpoint_bytes} count_limit=3 byte_limit={byte_limit}", counts.attempts, counts.durable, counts.bytes());
            }
            for (phase, actions, (counts, endpoint_bytes)) in measurements {
                let byte_limit = 3 * endpoint_bytes + 4096 + 1024 * actions;
                assert!(counts.attempts <= 3 && counts.bytes() <= byte_limit,
                    "{phase}: successful native actions={actions}, owned={OWNED_COUNT}, actual full-journal serializations={} (limit 3), bytes={} (limit {byte_limit}), durable={}",
                    counts.attempts, counts.bytes(), counts.durable);
            }
        },
    );
}
