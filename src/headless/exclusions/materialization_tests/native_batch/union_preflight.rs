//! First activation must preflight native prerequisites before publishing an Install.
use super::*;

const LINKED: &str = "BepInEx/plugins/ActivationLinkedExcluded.dll";

#[test]
fn owned_materializations_v4_preflights_native_restoration_namespace() {
    // Break caught: Install publishes into a planned native restoration temporary
    // name before whole-set preflight, so the later restore refuses after mutation.
    test_support::run(
        "headless::exclusions::materialization_tests::native_batch::union_preflight::owned_materializations_v4_preflights_native_restoration_namespace",
        "diagnostic-publication-owned-native-restoration-namespace",
        |f| async move {
            let (http, spt) = test_support::empty_manifest_client().await;
            let preserved = Preserved::seed(&f.dirs);
            // The existing native apply helper checks full snapshots against
            // OWNED_COUNT; establish its ordinary genuine-v4 fixture unchanged.
            let owned: Vec<_> = (0..OWNED_COUNT)
                .map(|n| format!("BepInEx/plugins/NamespaceOwned{n:02}.dll"))
                .collect();
            for path in &owned {
                write(&f.dirs.mod_overlay().join(path), ONE);
                assert!(!f.dirs.headless_upper(1).join(path).exists());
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
            assert_eq!(bound["version"], 4);
            assert_eq!(bound["materializations"]["files"].as_object().unwrap().len(), OWNED_COUNT);

            // Separate tracked native authority: real source, lower, upper and
            // production hide create the quarantine history and exact mask proof.
            let native = EXCLUDED[0];
            for root in [f.dirs.mod_overlay(), f.dirs.headless_base.clone(), f.dirs.headless_upper(1)] {
                write(&root.join(native), PUBLISHED);
            }
            let id = {
                let db = f.db.lock();
                let id = db.insert_mod(None, None, "Restoration namespace exclusion", None, "1", "local", None, None).unwrap();
                let hash = format!("{:032x}", xxhash_rust::xxh3::xxh3_128(PUBLISHED));
                db.insert_file(id, native, Some(&hash), Some(PUBLISHED.len() as i64)).unwrap();
                id
            };
            let observer = persistence::Observer::new(&state(&f.dirs, ""));
            group(&f, &[id], true);
            apply(&f, &guard, &observer, &[native], "hide").await;
            assert_exclusions(&f, &[native], true);
            let hidden = journal(&f.dirs);
            assert_eq!(hidden["generation"], bound["generation"]);
            assert_eq!(hidden["materializations"], bound["materializations"]);
            assert!(hidden["materializations"]["files"].get(native).is_none());

            group(&f, &[id], false);
            // Same existing deterministic XXH3 path-byte rule as restore_temp;
            // the actual later refusal, not this calculation, witnesses overlap.
            let temporary = Path::new(native).with_file_name(format!(
                ".quma-exclusion-restore-{:032x}",
                xxhash_rust::xxh3::xxh3_128(Path::new(native).as_os_str().as_encoded_bytes())
            ));
            let upper = f.dirs.headless_upper(1);
            assert!(!upper.join(&temporary).exists());
            assert!(!f.dirs.headless_base.join(&temporary).exists());
            write(&f.dirs.mod_overlay().join(&temporary), ONE);

            // Baselines follow every intentional publication/policy change.
            let journal_before = std::fs::read(state(&f.dirs, "journal.json")).unwrap();
            let receipt_before = std::fs::read(state(&f.dirs, "preparation.json")).unwrap();
            let upper_before = objects(&upper);
            let state_before = objects(&state(&f.dirs, ""));
            let base_before = objects(&f.dirs.headless_base);
            let source_before = objects(&f.dirs.mod_overlay());
            let generation_before = [
                xattr(&upper, GENERATION).unwrap(),
                xattr(&f.dirs.headless_overlay(1), GENERATION).unwrap(),
            ];
            let tokens_before: Vec<_> = owned.iter()
                .map(|path| xattr(&upper.join(path), TOKEN).unwrap())
                .collect();
            let policy = PolicySnapshot::load(&f.db.lock()).unwrap();
            let planned = reconcile::check_private_overlay(&f.dirs, &policy, 1).unwrap();
            assert!(planned.check_only);
            assert_eq!(planned.changed, 1);
            assert_eq!(planned.actions.iter()
                .filter(|a| a.outcome == "planned:restore-current")
                .map(|a| a.path.as_path()).collect::<Vec<_>>(), vec![Path::new(native)]);
            assert_eq!(objects(&upper), upper_before, "read-only plan mutated upper");
            assert_eq!(objects(&state(&f.dirs, "")), state_before, "read-only plan mutated state");
            assert_eq!(observer.take().attempts, 0, "read-only plan saved journal");
            let trace_before = std::fs::read_to_string(f.dirs.root.join("docker-requests.log")).unwrap();
            assert_eq!(trace_before.lines().collect::<Vec<_>>(),
                vec!["GET /containers/fika-headless-1/json HTTP/1.1"; 4]);
            assert_live_requests(&http, 1).await;

            let result = runtime::prepare_stopped_client(
                &f.manager, &f.dirs, &spt, policy, 1, guard.clone(),
            ).await;
            let failure = match result {
                Err(error) => format!("{error:#}"),
                Ok(_) => panic!("native restoration namespace conflict was not refused"),
            };
            assert!(failure.contains("restoration temporary path conflict"),
                "wrong refusal actor, not restoration namespace overlap: {failure}");
            assert_live_requests(&http, 2).await;
            let trace = std::fs::read_to_string(f.dirs.root.join("docker-requests.log")).unwrap();
            assert_eq!(trace.lines().collect::<Vec<_>>(),
                vec!["GET /containers/fika-headless-1/json HTTP/1.1"; 5],
                "wrong baseline/hide/refused-attempt trace: {trace}");
            assert_eq!(trace.strip_prefix(&trace_before).unwrap().lines().collect::<Vec<_>>(),
                vec!["GET /containers/fika-headless-1/json HTTP/1.1"]);
            guard.validate(&f.dirs, 1).unwrap();
            preserved.assert_unchanged();
            let counts = observer.take();
            println!("NATIVE_RESTORATION_NAMESPACE refusal={failure} temporary={} published={} journal_changed={} serializations={} durable={} baseline_version=4 https=2 inspects=5 starts=0",
                temporary.display(), upper.join(&temporary).exists(),
                std::fs::read(state(&f.dirs, "journal.json")).unwrap() != journal_before,
                counts.attempts, counts.durable);

            // First intended RED: the refused attempt must not have published
            // the previously absent temporary name or recorded its ownership.
            assert!(!upper.join(&temporary).exists(),
                "publication occupied the native restoration namespace before refusal");
            assert_eq!(std::fs::read(state(&f.dirs, "journal.json")).unwrap(), journal_before,
                "refusal advanced ownership/native journal before whole-set preflight");
            assert_eq!(std::fs::read(state(&f.dirs, "preparation.json")).unwrap(), receipt_before);
            assert_eq!(objects(&upper), upper_before, "private payload/mask/metadata changed");
            assert_eq!(objects(&state(&f.dirs, "")), state_before, "history or progress metadata changed");
            assert_eq!(objects(&f.dirs.headless_base), base_before);
            assert_eq!(objects(&f.dirs.mod_overlay()), source_before);
            assert_eq!([
                xattr(&upper, GENERATION).unwrap(),
                xattr(&f.dirs.headless_overlay(1), GENERATION).unwrap(),
            ], generation_before);
            assert_eq!(owned.iter().map(|path| xattr(&upper.join(path), TOKEN).unwrap()).collect::<Vec<_>>(), tokens_before);
            assert_eq!(counts.attempts, 0, "refused preparation attempted a full-journal save");
            assert_eq!(counts.bytes(), 0);
            assert_eq!(counts.durable, 0);
            assert_exclusions(&f, &[native], true);
            for path in &owned {
                assert_owned_path(&f.dirs, path, ONE);
            }
        },
    );
}

#[derive(Debug, PartialEq, Eq)]
struct UnchangedObject {
    dev: u64,
    ino: u64,
    mode: u32,
    links: u64,
    size: u64,
    mtime: (i64, i64),
    ctime: (i64, i64),
    bytes: Option<Vec<u8>>,
}

// Observe actual backing/state objects, including directory entries and times;
// exclude atime because verification reads are allowed to change it.
fn objects(root: &Path) -> BTreeMap<PathBuf, UnchangedObject> {
    fn visit(root: &Path, relative: &Path, found: &mut BTreeMap<PathBuf, UnchangedObject>) {
        let path = root.join(relative);
        let m = std::fs::symlink_metadata(&path).unwrap();
        found.insert(
            relative.to_path_buf(),
            UnchangedObject {
                dev: m.dev(),
                ino: m.ino(),
                mode: m.mode(),
                links: m.nlink(),
                size: m.len(),
                mtime: (m.mtime(), m.mtime_nsec()),
                ctime: (m.ctime(), m.ctime_nsec()),
                bytes: m.is_file().then(|| std::fs::read(&path).unwrap()),
            },
        );
        if m.is_dir() {
            for child in std::fs::read_dir(path).unwrap() {
                visit(root, &relative.join(child.unwrap().file_name()), found);
            }
        }
    }
    let mut found = BTreeMap::new();
    visit(root, Path::new(""), &mut found);
    found
}

#[test]
fn owned_materializations_first_v4_activation_preflights_native_hardlinks() {
    // Break caught: v3 planning admits the linked native object, then Install
    // publishes/upgrades before v4 native preflight rejects that same object.
    test_support::run(
        "headless::exclusions::materialization_tests::native_batch::union_preflight::owned_materializations_first_v4_activation_preflights_native_hardlinks",
        "diagnostic-publication-owned-native-hardlink-activation",
        |f| async move {
            let (http, spt) = test_support::empty_manifest_client().await;
            let preserved = Preserved::seed(&f.dirs);
            let transition = crate::server_transition::acquire(&f.dirs).await.unwrap();
            transition.validate(&f.dirs).unwrap();
            let policy_guard = lifecycle::acquire(&f.dirs, 1).unwrap();
            let guard = PreparationGuard::from_held(&f.dirs, 1, transition, policy_guard).unwrap();

            // Empty actual inventory establishes genuine v3 generation/history
            // and a real preparation receipt, without creating an OwnedPayload.
            prepare(&f, &spt, &guard).await;
            assert_live_requests(&http, 1).await;
            let baseline = journal(&f.dirs);
            assert_eq!(baseline["version"], 3);
            assert!(baseline["generation"].is_object());
            assert!(baseline["materializations"].is_null());
            assert!(baseline["entries"].as_object().unwrap().is_empty());
            let journal_before = std::fs::read(state(&f.dirs, "journal.json")).unwrap();
            let receipt_before = std::fs::read(state(&f.dirs, "preparation.json")).unwrap();
            let generation_before = [
                xattr(&f.dirs.headless_upper(1), GENERATION).unwrap(),
                xattr(&f.dirs.headless_overlay(1), GENERATION).unwrap(),
            ];
            for (field, proof) in ["upper_proof", "overlay_proof"].into_iter().zip(&generation_before) {
                assert_eq!(baseline["generation"][field], std::str::from_utf8(proof).unwrap());
            }

            for root in [f.dirs.mod_overlay(), f.dirs.headless_base.clone(), f.dirs.headless_upper(1)] {
                write(&root.join(LINKED), PUBLISHED);
            }
            let id = {
                let db = f.db.lock();
                let id = db.insert_mod(None, None, "Activation linked exclusion", None, "1", "local", None, None).unwrap();
                let hash = format!("{:032x}", xxhash_rust::xxh3::xxh3_128(PUBLISHED));
                db.insert_file(id, LINKED, Some(&hash), Some(PUBLISHED.len() as i64)).unwrap();
                id
            };
            group(&f, &[id], true);
            let upper = f.dirs.headless_upper(1);
            let linked = upper.join(LINKED);
            let alias = upper.join("operator-native-hardlink-alias");
            std::fs::hard_link(&linked, &alias).unwrap();
            let linked_metadata = std::fs::symlink_metadata(&linked).unwrap();
            let alias_metadata = std::fs::symlink_metadata(&alias).unwrap();
            assert_eq!(linked_metadata.nlink(), 2);
            assert_eq!((linked_metadata.dev(), linked_metadata.ino()), (alias_metadata.dev(), alias_metadata.ino()));
            for root in [f.dirs.mod_overlay(), f.dirs.headless_base.clone()] {
                assert_eq!(std::fs::symlink_metadata(root.join(LINKED)).unwrap().nlink(), 1);
            }
            assert!(xattr(&linked, TOKEN).is_none());
            assert!(!upper.join(REL).exists());
            write(&f.dirs.mod_overlay().join(REL), ONE);
            let upper_before = objects(&upper);
            let state_before = objects(&state(&f.dirs, ""));
            let base_before = objects(&f.dirs.headless_base);
            let source_before = objects(&f.dirs.mod_overlay());
            let observer = persistence::Observer::new(&state(&f.dirs, ""));
            let policy = PolicySnapshot::load(&f.db.lock()).unwrap();
            let result = runtime::prepare_stopped_client(
                &f.manager, &f.dirs, &spt, policy, 1, guard.clone(),
            ).await;
            let failure = match result {
                Err(error) => format!("{error:#}"),
                Ok(_) => panic!("linked native prerequisite was not refused"),
            };
            assert_live_requests(&http, 2).await;
            guard.validate(&f.dirs, 1).unwrap();
            preserved.assert_unchanged();
            assert!(failure.contains("unsafe native proof object") && failure.contains(LINKED),
                "wrong refusal actor, not the activation-preflight regression: {failure}");
            let trace = std::fs::read_to_string(f.dirs.root.join("docker-requests.log")).unwrap();
            assert_eq!(trace.lines().collect::<Vec<_>>(),
                vec!["GET /containers/fika-headless-1/json HTTP/1.1"; 3],
                "wrong preparation phase trace, not the activation-preflight regression: {trace}");
            println!("NATIVE_ACTIVATION_HARDLINK refusal={failure} baseline_version=3 https=2 linked_names=2 inspects=3 starts=0");

            // The expected RED is here, after the real native refusal is proven:
            // unrelated Install must not publish or upgrade the genuine v3 journal.
            assert_eq!(std::fs::read(state(&f.dirs, "journal.json")).unwrap(), journal_before,
                "native prerequisite refusal advanced the v3 journal before whole-set preflight");
            assert_eq!(std::fs::read(state(&f.dirs, "preparation.json")).unwrap(), receipt_before);
            assert!(!upper.join(REL).exists(), "unrelated Install published before native refusal");
            assert_eq!(objects(&upper), upper_before, "private objects/links/native metadata changed");
            assert_eq!(objects(&state(&f.dirs, "")), state_before, "history or native progress metadata changed");
            assert_eq!(objects(&f.dirs.headless_base), base_before);
            assert_eq!(objects(&f.dirs.mod_overlay()), source_before);
            assert_eq!([
                xattr(&upper, GENERATION).unwrap(),
                xattr(&f.dirs.headless_overlay(1), GENERATION).unwrap(),
            ], generation_before);
            assert_eq!(observer.take().attempts, 0, "refused activation attempted a full-journal save");
            assert_eq!(std::fs::read(&linked).unwrap(), PUBLISHED);
            assert_eq!(std::fs::read(&alias).unwrap(), PUBLISHED);
            assert_eq!(std::fs::symlink_metadata(&linked).unwrap().nlink(), 2);
            assert_eq!(std::fs::symlink_metadata(&alias).unwrap().nlink(), 2);
        },
    );
}
