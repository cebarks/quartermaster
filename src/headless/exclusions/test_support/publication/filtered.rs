//! Complete manifest validation on a genuinely policy-filtered private client.
use super::{
    assert_filtered_request_time, manifest, protected_snapshot, seed, trace, OwnedManifest, VALID,
};
use crate::{
    db::Database,
    dirs::QumaDirs,
    headless::exclusions::{lifecycle, PolicyOperationGuard, PolicySnapshot},
};
use futures_util::FutureExt;
use sha2::Digest;
use std::{collections::BTreeSet, path::Path, sync::atomic::Ordering};

#[test]
fn b1_input_availability() {
    let db = Database::open_in_memory().unwrap();
    let id = db
        .insert_mod(
            None,
            None,
            "Disabled parent",
            None,
            "1",
            "local",
            None,
            None,
        )
        .unwrap();
    db.insert_file(id, "BepInEx/plugins/Disabled.dll", None, None)
        .unwrap();
    db.conn()
        .execute("UPDATE installed_mods SET disabled = 1 WHERE id = ?1", [id])
        .unwrap();
    let legacy = PolicySnapshot::load(&db).unwrap();
    assert!(
        !legacy.files[Path::new("BepInEx/plugins/Disabled.dll")].excluded,
        "non-full group-only reconciliation must remain unchanged"
    );
    let facts = crate::headless::provisioning::inventory::Facts::load(&db).unwrap();
    let policy = facts.policy().unwrap();
    assert!(
        policy.files[Path::new("BepInEx/plugins/Disabled.dll")].excluded,
        "disabled owner was rediscovered as an eligible untracked source"
    );
}

#[tokio::test]
async fn b1_input_availability_owners_and_sealed_uninstall() {
    use crate::headless::provisioning::inventory::{observe, Availability, Facts};
    for case in [
        "parent-disabled",
        "addon-disabled",
        "parent-excluded",
        "missing-enabled",
        "unsealed-uninstall",
        "sealed-uninstall",
    ] {
        let f = manifest::B1Publication::new("SPT_Runtime").await;
        let path = "BepInEx/plugins/Owned.dll";
        let hash = format!("{:032x}", xxhash_rust::xxh3::xxh3_128(b"owned"));
        let mut facts = {
            let db = f.db.lock();
            let parent = db
                .insert_mod(None, None, "Owner", None, "1", "local", None, None)
                .unwrap();
            if case == "addon-disabled" || case == "parent-disabled" {
                let addon = db
                    .insert_addon(1, parent, 1, "Addon", None, "1", None)
                    .unwrap();
                db.insert_addon_file(addon, path, Some(&hash), Some(5))
                    .unwrap();
                if case == "addon-disabled" {
                    db.conn()
                        .execute(
                            "UPDATE installed_addons SET disabled = 1 WHERE id = ?1",
                            [addon],
                        )
                        .unwrap();
                } else {
                    db.conn()
                        .execute(
                            "UPDATE installed_mods SET disabled = 1 WHERE id = ?1",
                            [parent],
                        )
                        .unwrap();
                }
            } else if !case.ends_with("uninstall") {
                db.insert_file(parent, path, Some(&hash), Some(5)).unwrap();
            }
            if case == "parent-excluded" {
                let group = db
                    .insert_group("Excluded", "excluded", "optional", true)
                    .unwrap();
                db.set_mod_group(parent, Some(group)).unwrap();
            }
            Facts::load(&db).unwrap()
        };
        if case == "parent-disabled" || case == "addon-disabled" || case == "parent-excluded" {
            f.write(path, b"owned");
        }
        if case.ends_with("uninstall") {
            let prior = format!("{:x}", sha2::Sha256::digest(b"owned"));
            facts
                .previous
                .insert(Path::new(path).to_owned(), prior.clone());
            if case == "sealed-uninstall" {
                facts
                    .sealed_removals
                    .insert(Path::new(path).to_owned(), prior);
            }
        }
        let before = f.snapshot();
        let observed = observe(&f.source(), facts).await;
        if case == "unsealed-uninstall" {
            let error = observed
                .err()
                .expect("absence was treated as uninstall evidence");
            assert!(
                error.to_string().contains("without removal evidence"),
                "{error:#}"
            );
        } else {
            let observation = observed.unwrap_or_else(|error| panic!("{case}: {error:#}"));
            assert_eq!(observation.complete, case != "missing-enabled", "{case}");
            assert!(
                !observation.inventory.files.contains_key(Path::new(path)),
                "{case}"
            );
            let expected = match case {
                "missing-enabled" => Availability::Unavailable,
                "sealed-uninstall" => Availability::Removed,
                _ => Availability::Exclude,
            };
            assert_eq!(
                observation.availability[Path::new(path)],
                expected,
                "{case}"
            );
        }
        assert_eq!(f.snapshot(), before, "{case}");
    }
}

#[tokio::test]
async fn b1_input_availability_managed_and_conflicting_claims() {
    use crate::headless::provisioning::inventory::{observe, Role};
    for case in [
        "valid",
        "pending",
        "wrong-hash",
        "missing-size",
        "nested",
        "unknown-client",
        "portable-alias",
    ] {
        let f = manifest::B1Publication::new("SPT_Runtime").await;
        let path = match case {
            "nested" => "EscapeFromTarkov_Data/Managed/nested/Dep.dll",
            "unknown-client" => "BepInEx/unknown/Dep.dll",
            _ => "EscapeFromTarkov_Data/Managed/Dep.dll",
        };
        let hash = format!("{:032x}", xxhash_rust::xxh3::xxh3_128(b"managed"));
        {
            let db = f.db.lock();
            let id = db
                .insert_mod(None, None, "Managed", None, "1", "local", None, None)
                .unwrap();
            let file = db
                .insert_file(
                    id,
                    path,
                    Some(if case == "wrong-hash" {
                        "00000000000000000000000000000000"
                    } else {
                        &hash
                    }),
                    if case == "missing-size" {
                        None
                    } else {
                        Some(7)
                    },
                )
                .unwrap();
            if case == "pending" {
                db.conn()
                    .execute(
                        "INSERT INTO pending_file_rehashes (file_id) VALUES (?1)",
                        [file],
                    )
                    .unwrap();
            }
            if case == "portable-alias" {
                let other = db
                    .insert_mod(None, None, "Other", None, "1", "local", None, None)
                    .unwrap();
                db.insert_file(
                    other,
                    "EscapeFromTarkov_Data/Managed/dep.dll",
                    Some("00000000000000000000000000000000"),
                    Some(7),
                )
                .unwrap();
            }
        }
        f.write(path, b"managed");
        f.write(
            "EscapeFromTarkov_Data/Managed/Untracked.dll",
            b"never sweep",
        );
        let observed = observe(&f.source(), f.facts()).await;
        if case == "valid" {
            let observation = observed.unwrap();
            assert!(observation.complete);
            assert_eq!(observation.roles[Path::new(path)], Role::Managed);
            assert_eq!(observation.inventory.files.len(), 1);
        } else {
            let error = observed
                .err()
                .unwrap_or_else(|| panic!("{case} was admitted"));
            let expected = match case {
                "pending" => "pending recorded baseline",
                "wrong-hash" | "missing-size" => "recorded hash/size verification",
                "nested" | "unknown-client" => "unsupported tracked client payload",
                "portable-alias" => "portable tracked path alias",
                _ => unreachable!(),
            };
            assert!(format!("{error:#}").contains(expected), "{case}: {error:#}");
        }
    }
}

// Counterfactual: group exclusion skips validation of an enabled tracked source.
async fn excluded_source_refuses(case: &str) {
    use crate::headless::provisioning::inventory::{observe, Availability};
    for runtime in ["SPT", "SPT_Runtime"] {
        for path in [
            "BepInEx/plugins/Excluded.dll",
            "EscapeFromTarkov_Data/Managed/Excluded.dll",
        ] {
            let f = manifest::B1Publication::new(runtime).await;
            {
                let db = f.db.lock();
                let owner = db
                    .insert_mod(None, None, "Excluded", None, "1", "local", None, None)
                    .unwrap();
                let group = db
                    .insert_group("Excluded", "excluded", "optional", true)
                    .unwrap();
                db.set_mod_group(owner, Some(group)).unwrap();
                let hash = format!("{:032x}", xxhash_rust::xxh3::xxh3_128(b"original"));
                let file = db.insert_file(owner, path, Some(&hash), Some(8)).unwrap();
                if case == "pending" {
                    db.conn()
                        .execute(
                            "INSERT INTO pending_file_rehashes (file_id) VALUES (?1)",
                            [file],
                        )
                        .unwrap();
                }
            }
            if case != "missing" {
                f.write(
                    path,
                    if case == "changed" {
                        b"replaced"
                    } else {
                        b"original"
                    },
                );
            }
            if case == "masked" {
                let mask = f
                    .dirs
                    .mod_overlay()
                    .join(Path::new(path).parent().unwrap())
                    .join(".wh.Excluded.dll");
                std::fs::create_dir_all(mask.parent().unwrap()).unwrap();
                std::fs::write(mask, b"").unwrap();
            }
            let mut facts = f.facts();
            facts.previous.insert(
                Path::new(path).to_owned(),
                format!("{:x}", sha2::Sha256::digest(b"original")),
            );
            let before = f.snapshot();
            let result = observe(&f.source(), facts).await;
            let accepted = result.as_ref().is_ok_and(|o| o.complete);
            assert_eq!(
                accepted,
                case == "valid",
                "{runtime} {path} {case}: excluded enabled source escaped validation"
            );
            if case == "valid" {
                assert_eq!(
                    result.unwrap().availability[Path::new(path)],
                    Availability::Exclude
                );
            }
            assert_eq!(f.snapshot(), before);
        }
    }
}

#[tokio::test]
async fn b1_fix_excluded_missing() {
    excluded_source_refuses("missing").await;
}
#[tokio::test]
async fn b1_fix_excluded_masked() {
    excluded_source_refuses("masked").await;
}
#[tokio::test]
async fn b1_fix_excluded_pending() {
    excluded_source_refuses("pending").await;
}
#[tokio::test]
async fn b1_fix_excluded_changed() {
    excluded_source_refuses("changed").await;
}
#[tokio::test]
async fn b1_fix_excluded_valid() {
    excluded_source_refuses("valid").await;
}

// Counterfactuals: tombstones match only exact names, ignore replacement bytes,
// or let a disabled owner excuse contradictory historical digest evidence.
#[tokio::test]
async fn b1_fix_history_suppression() {
    use crate::headless::provisioning::inventory::observe;
    for runtime in ["SPT", "SPT_Runtime"] {
        for case in ["case-alias", "replacement", "inconsistent", "stale-control"] {
            let f = manifest::B1Publication::new(runtime).await;
            let source = Path::new("BepInEx/plugins/Old.dll");
            let digest = format!("{:x}", sha2::Sha256::digest(b"original"));
            if case == "inconsistent" {
                let db = f.db.lock();
                let owner = db
                    .insert_mod(None, None, "Disabled", None, "1", "local", None, None)
                    .unwrap();
                db.insert_file(owner, source.to_str().unwrap(), None, None)
                    .unwrap();
                db.conn()
                    .execute(
                        "UPDATE installed_mods SET disabled = 1 WHERE id = ?1",
                        [owner],
                    )
                    .unwrap();
            }
            let mut facts = f.facts();
            facts.previous.insert(source.to_owned(), digest.clone());
            facts.sealed_removals.insert(
                source.to_owned(),
                if case == "inconsistent" {
                    "0".repeat(64)
                } else {
                    digest
                },
            );
            if case != "inconsistent" {
                f.write(
                    if case == "case-alias" {
                        "BepInEx/plugins/old.dll"
                    } else {
                        source.to_str().unwrap()
                    },
                    if case == "replacement" {
                        b"replaced"
                    } else {
                        b"original"
                    },
                );
            }
            let before = f.snapshot();
            let result = observe(&f.source(), facts).await;
            assert_eq!(
                result.as_ref().is_ok_and(|o| o.complete),
                case == "stale-control",
                "{runtime} {case}: historical suppression admitted inconsistent source evidence"
            );
            if case == "stale-control" {
                assert!(result.unwrap().inventory.files.is_empty());
            }
            assert_eq!(f.snapshot(), before);
        }
    }
}

#[tokio::test]
async fn b1_fix_historical_managed_requires_current_owner() {
    use crate::headless::provisioning::inventory::observe;
    for runtime in ["SPT", "SPT_Runtime"] {
        for (case, bytes) in [("unchanged", b"original"), ("replacement", b"replaced")] {
            let f = manifest::B1Publication::new(runtime).await;
            let source = Path::new("EscapeFromTarkov_Data/Managed/Dep.dll");
            f.write(source.to_str().unwrap(), bytes);
            let mut facts = f.facts();
            facts.previous.insert(
                source.to_owned(),
                format!("{:x}", sha2::Sha256::digest(b"original")),
            );
            let before = f.snapshot();
            let result = observe(&f.source(), facts).await;
            assert!(
                result.is_err(),
                "{runtime} {case}: historical Managed source without a current owner was admitted"
            );
            if let Ok(observation) = result {
                assert!(!observation.inventory.files.contains_key(source));
            }
            assert_eq!(f.snapshot(), before, "{runtime} {case}");
        }
    }
}

#[tokio::test]
async fn b1_fix_history_inconsistent_disabled() {
    use crate::headless::provisioning::inventory::observe;
    let f = manifest::B1Publication::new("SPT_Runtime").await;
    let path = "BepInEx/plugins/Old.dll";
    {
        let db = f.db.lock();
        let owner = db
            .insert_mod(None, None, "Disabled", None, "1", "local", None, None)
            .unwrap();
        db.insert_file(owner, path, None, None).unwrap();
        db.conn()
            .execute(
                "UPDATE installed_mods SET disabled = 1 WHERE id = ?1",
                [owner],
            )
            .unwrap();
    }
    let mut facts = f.facts();
    facts.previous.insert(
        path.into(),
        format!("{:x}", sha2::Sha256::digest(b"original")),
    );
    facts.sealed_removals.insert(path.into(), "0".repeat(64));
    assert!(
        observe(&f.source(), facts).await.is_err(),
        "disabled owner excused inconsistent historical hashes"
    );
}

const TARGET: &str = "BepInEx/plugins/BaseOnly.dll";
const TRACKED_HASH: &str = "05d9d82d90ff93c314d41d347b58076e";
const SOURCE_SHA256: &str = "5975e357ef8331a9d86082f1cf445a05b4200fdd0d621aecfd4ee8cba3a5059f";

// Ignoring policy copies BaseOnly; filtering the complete identity down to six
// loses inventory authority. Trusting an old filtered receipt without refetching
// the whole typed, semantic and source-verified manifest admits invalid bodies.
// Collapsing duplicate raw keys/identities or stopping at the first valid row
// likewise admits refusals. These are counterfactuals, not production mutations.
pub(crate) fn expected(name: &str) -> Option<manifest::CaseSpec> {
    name.strip_prefix("diagnostic-publication-filtered-")
        .and_then(|id| manifest::cases().iter().find(|case| case.id == id).copied())
}

pub(crate) fn assert_trace(case: manifest::CaseSpec, lines: &[String]) {
    manifest::assert_trace(case, lines);
}

pub(super) fn assert_policy(d: &QumaDirs) {
    let db = Database::open(&d.db_path()).unwrap();
    let groups = db.list_groups().unwrap();
    assert_eq!(groups.len(), 1);
    assert!(groups[0].exclude_headless);
    let mods = db.list_mods().unwrap();
    assert_eq!(mods.len(), 1);
    assert_eq!(mods[0].group_id, Some(groups[0].id));
    let files = db.get_files_for_mod(mods[0].id).unwrap();
    assert_eq!(files.len(), 1);
    assert_eq!(files[0].file_path, TARGET);
    assert_eq!(files[0].file_hash.as_deref(), Some(TRACKED_HASH));
    assert_eq!(files[0].file_size, Some(10));
    let policy = PolicySnapshot::load(&db).unwrap();
    let entry = policy
        .files
        .get(Path::new(TARGET))
        .expect("DB-loaded excluded policy missing");
    assert_eq!(policy.files.len(), 1);
    assert!(entry.excluded);
    assert_eq!(entry.hash.as_deref(), Some(TRACKED_HASH));
    assert_eq!(entry.size, Some(10));
    let source = std::fs::read(d.spt_server.join(TARGET)).unwrap();
    assert_eq!(source, b"base-only\n");
    assert_eq!(
        format!("{:x}", sha2::Sha256::digest(&source)),
        SOURCE_SHA256
    );
    assert!(!d.headless_base.join(TARGET).exists());
    assert!(!d.headless_upper(1).join(TARGET).exists());
}

fn assert_contender_busy(dirs: &QumaDirs, case: manifest::CaseSpec, phase: &str) {
    let error = PolicyOperationGuard::acquire(dirs, 1)
        .expect_err("competing client-1 policy guard acquired during filtered transition");
    assert_eq!(error.to_string(), "headless policy operation is busy");
    assert!(
        matches!(
            error.downcast_ref::<std::fs::TryLockError>(),
            Some(std::fs::TryLockError::WouldBlock)
        ),
        "competing guard failed for a reason other than BUSY: {error:#}"
    );
    println!(
        "FILTERED_GUARD_HELD id={} phase={phase} contender=busy",
        case.id
    );
}

pub(crate) fn run_filtered_matrix(test_name: &'static str) {
    if std::env::var_os("QUMA_TASK2_ROOT").is_some() {
        let selected = std::env::var("QUMA_TASK2_CASE").expect("child case identity");
        let case = expected(&selected).expect("unknown filtered manifest ID");
        super::super::run(
            test_name,
            &selected,
            |f| async move { run_case(f, case).await },
        );
        return;
    }
    let mut completed = BTreeSet::new();
    for &case in manifest::cases() {
        assert_eq!(case.body.len(), case.size, "{} literal size", case.id);
        assert_eq!(
            format!("{:x}", sha2::Sha256::digest(case.body.as_bytes())),
            case.sha256,
            "{} literal SHA256",
            case.id
        );
        let name = format!("diagnostic-publication-filtered-{}", case.id);
        super::super::run(test_name, &name, |f| async move { run_case(f, case).await });
        assert!(
            completed.insert(case.id),
            "duplicate filtered execution {}",
            case.id
        );
        println!(
            "FILTERED_MATRIX_COMPLETE id={} sha256={} size={} stage={}",
            case.id, case.sha256, case.size, case.stage
        );
    }
    assert_eq!(completed.len(), 35);
    assert_eq!(completed, manifest::cases().iter().map(|c| c.id).collect());
    println!("FILTERED_MATRIX_RECONCILED actual_unique={} controls=2 refusals=33 typed_decode=21 inventory_semantics=9 source_verification=3", completed.len());
}

async fn run_case(f: super::super::Fixture, case: manifest::CaseSpec) {
    assert_eq!(
        std::env::var("QUMA_TASK2_CASE").unwrap(),
        format!("diagnostic-publication-filtered-{}", case.id)
    );
    let mut server = OwnedManifest::start();
    let result = std::panic::AssertUnwindSafe(async {
        let mut config = crate::config::Config::default();
        config.server_host = Some("127.0.0.1".into());
        config.server_port = Some(server.port);
        config.save(&f.dirs.config_path()).unwrap();
        let spt = crate::spt::server::SptClient::new("127.0.0.1", server.port).unwrap();
        seed(&f.dirs);
        let queued = f.dirs.root.join("queue/queued.txt");
        std::fs::create_dir_all(queued.parent().unwrap()).unwrap();
        std::fs::write(queued, b"queued sentinel\n").unwrap();
        assert!(!f.dirs.root.join("headless-policy/client-1/preparation.json").exists());
        assert!(!f.dirs.headless_base.join(TARGET).exists());
        assert!(!f.dirs.headless_upper(1).join(TARGET).exists());
        {
            let db = f.db.lock();
            let id = db.insert_mod(None, None, "BaseOnly", None, "1", "local", None, None).unwrap();
            let group = db.insert_group("No Headless", "no-headless", "optional", true).unwrap();
            assert_eq!(db.set_mod_group(id, Some(group)).unwrap(), 1);
            db.insert_file(id, TARGET, Some(TRACKED_HASH), Some(10)).unwrap();
        }
        assert_policy(&f.dirs);
        println!("FILTERED_POLICY id={} path={} excluded=true xxh3_128={} size=10 source_sha256={} lower_absent=true upper_absent=true", case.id, TARGET, TRACKED_HASH, SOURCE_SHA256);
        let policy = PolicySnapshot::load(&f.db.lock()).unwrap();
        let guard = crate::headless::exclusions::test_support::preparation_guard(&f.dirs, 1).unwrap();
        super::super::super::reconcile_private_overlay(&f.dirs, &policy, 1, &guard).unwrap();
        drop(guard);
        let guard = crate::headless::exclusions::test_support::preparation_guard(&f.dirs, 1).unwrap();
        lifecycle::start_locked(&f.manager, &f.dirs, &spt, &f.db, 1, guard).await.unwrap();
        assert_eq!(server.requests.load(Ordering::SeqCst), 1);
        assert_filtered_request_time(&f.dirs);
        assert_policy(&f.dirs);
        let baseline = trace(&f.dirs);
        assert_eq!(baseline.iter().filter(|s| s.contains("/start")).count(), 1);
        assert_eq!(baseline.iter().filter(|s| s.contains("/stop")).count(), 0);
        let receipt = std::fs::read(f.dirs.root.join("headless-policy/client-1/preparation.json")).unwrap();
        let guard = crate::headless::exclusions::test_support::preparation_guard(&f.dirs, 1).unwrap();
        guard.validate(&f.dirs, 1).unwrap();
        f.manager.stop("fika-headless-1").await.unwrap();
        assert!(!f.manager.is_running("fika-headless-1").await.unwrap(), "owned client not stopped");
        guard.validate(&f.dirs, 1).unwrap();
        assert_contender_busy(&f.dirs, case, "before-response-replacement");
        *server.body.lock().unwrap() = case.body;
        let before = protected_snapshot(&f.dirs);
        let prior = trace(&f.dirs);
        assert_eq!(prior.iter().filter(|s| s.contains("/stop")).count(), 1);
        assert_eq!(server.requests.load(Ordering::SeqCst), 1);
        assert_policy(&f.dirs);
        println!("FILTERED_BASELINE id={} https_requests=1 receipt_sha256={:x} receipt_bytes={} inventory={} receipt_count=6 protected_paths={} root_ids={:?} docker_trace={prior:?}", case.id, sha2::Sha256::digest(&receipt), receipt.len(), super::INVENTORY, before.0.len(), before.1);
        guard.validate(&f.dirs, 1).unwrap();
        assert_contender_busy(&f.dirs, case, "before-second-start");
        let outcome = lifecycle::start_locked(&f.manager, &f.dirs, &spt, &f.db, 1, guard.clone()).await;
        let after = trace(&f.dirs);
        assert_eq!(server.requests.load(Ordering::SeqCst), 2, "case={} not refetched", case.id);
        let served = server.served.lock().unwrap().clone();
        assert_eq!(served.len(), 2);
        assert_eq!(served[0], (format!("{:x}", sha2::Sha256::digest(VALID.as_bytes())), VALID.len()));
        assert_eq!(served[1], (case.sha256.to_owned(), case.size), "case={} served wrong bytes", case.id);
        let delta = &after[prior.len()..];
        if case.stage == "control" {
            outcome.unwrap_or_else(|error| panic!("case={} positive refused: {error:#}", case.id));
            assert_eq!(delta.iter().filter(|s| s.contains("/start")).count(), 1);
            assert!(delta.iter().all(|s| s.contains("/json") || s.contains("/start")), "control lifecycle delta: {delta:?}");
            assert_filtered_request_time(&f.dirs);
            assert_eq!(protected_snapshot(&f.dirs), before, "case={} positive changed durable state", case.id);
        } else {
            let error = outcome.expect_err("invalid manifest started");
            let full = format!("{error:#}");
            assert!(full.contains(case.context), "case={} stage={} wrong refusal: {full}", case.id, case.stage);
            assert!(delta.iter().all(|s| s == "GET /containers/fika-headless-1/json HTTP/1.1"), "case={} refusal Docker writes: {delta:?}", case.id);
            assert_eq!(std::fs::read(f.dirs.root.join("headless-policy/client-1/preparation.json")).unwrap(), receipt);
            assert_eq!(protected_snapshot(&f.dirs), before, "case={} refusal changed state", case.id);
            println!("FILTERED_ERROR id={} stage={} context={} actual={full}", case.id, case.stage, case.context);
        }
        guard.validate(&f.dirs, 1).unwrap();
        assert_contender_busy(&f.dirs, case, "after-second-outcome");
        assert_policy(&f.dirs);
        println!("FILTERED_WITNESS id={} stage={} baseline_https=1 baseline_start=1 intentional_stop=1 second_https=1 served_sha256={} served_size={} second_outcome={} docker_delta={delta:?} receipt_bytes={} receipt_count=6 inventory={} protected_paths={} root_ids={:?} excluded_absent=true policy_excluded=true state_preserved=true", case.id, case.stage, served[1].0, served[1].1, if case.stage == "control" { "start" } else { "refusal" }, receipt.len(), super::INVENTORY, before.0.len(), before.1);
        guard.validate(&f.dirs, 1).unwrap();
        assert_contender_busy(&f.dirs, case, "before-release");
        drop(guard);
    }).catch_unwind().await;
    let join = server.stop_join();
    let closed = std::net::TcpStream::connect(("127.0.0.1", server.port)).is_err();
    println!(
        "FILTERED_HTTPS_CLEANUP id={} joined={} closed={closed}",
        case.id,
        join.is_ok()
    );
    assert!(
        join.is_ok() && closed,
        "case={} HTTPS cleanup failed",
        case.id
    );
    if let Err(panic) = result {
        std::panic::resume_unwind(panic);
    }
}
