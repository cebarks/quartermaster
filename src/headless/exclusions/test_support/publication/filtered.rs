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
