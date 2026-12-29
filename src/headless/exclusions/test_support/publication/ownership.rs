//! Owned ordinary-start consumer cases for publication ownership and receipts.
use super::{
    preserved_path, protected_snapshot, seed, trace, Fixture, OwnedManifest, OUTPUT, PRESERVED,
};
use crate::{
    dirs::QumaDirs,
    headless::{
        exclusions::{lifecycle, PolicyOperationGuard, PolicySnapshot},
        provisioning::{
            success_observer::{self, Observation},
            VerificationMode,
        },
    },
};
use futures_util::FutureExt;
use sha2::Digest;
use std::{
    collections::{BTreeMap, BTreeSet},
    os::unix::fs::MetadataExt,
    path::Path,
    sync::atomic::Ordering,
};

const PREFIX: &str = "diagnostic-publication-ownership-";
const CUSTOM: &[u8] = b"[General]\nSetting = operator\n";
const CUSTOM_HASH: &str = "e816c1c37aa520df2f169fbb3c8660a9ae30ea835e5110182a85dcfb6326cc0b";
const CASES: [(&str, bool, bool); 9] = [
    ("matching-unowned-never-adds-path-authority", false, true),
    (
        "verified-unowned-refuses-later-publication-replacement",
        true,
        false,
    ),
    ("differing-unowned-plugin-no-overwrite", false, false),
    ("existing-custom-published-default-preserved", false, true),
    ("old-receipt-version-private-edit", true, false),
    ("stale-upper-receipt-private-edit", true, false),
    ("stale-inventory-receipt-private-edit", true, false),
    ("malformed-receipt-preserved", true, false),
    ("stale-marker-valid-bytes-real-reverification", true, true),
];

#[test]
fn existing_custom_published_default_survives_ordinary_start() {
    const NAME: &str = "headless::exclusions::test_support::publication::ownership::existing_custom_published_default_survives_ordinary_start";
    super::super::run(
        NAME,
        "diagnostic-publication-ownership-existing-custom-published-default-preserved",
        |f| async move {
            run_case(f, "existing-custom-published-default-preserved").await;
        },
    );
}

pub(crate) fn run_ownership_matrix(test_name: &'static str) {
    if std::env::var_os("QUMA_TASK2_ROOT").is_some() {
        let case = std::env::var("QUMA_TASK2_CASE").unwrap();
        let id = case.strip_prefix(PREFIX).expect("ownership child prefix");
        assert!(
            CASES.iter().any(|spec| spec.0 == id),
            "unknown ownership child"
        );
        super::super::run(test_name, &case, |f| async move { run_case(f, id).await });
        return;
    }
    let mut census = BTreeSet::new();
    for (id, baseline, positive) in CASES {
        let case = format!("{PREFIX}{id}");
        super::super::run(test_name, &case, |f| async move { run_case(f, id).await });
        assert!(census.insert(id));
        println!("OWNERSHIP_MATRIX_CASE id={id} baseline={baseline} positive={positive}");
    }
    assert_eq!(census.len(), 9);
    assert_eq!(census, CASES.iter().map(|spec| spec.0).collect());
    println!("OWNERSHIP_MATRIX_RECONCILED unique=9 positive=3 refusal=6 busy=36");
}

fn observation_matches(observations: &[Observation], root: &Path) -> bool {
    matches!(observations, [o]
        if o.root == root && o.client == 1 && o.phase == "second-ordinary-start"
            && o.mode == VerificationMode::Cached && o.guarded && o.completed == 7
            && o.pending == 0 && o.conflicting.is_empty() && o.cached == 0
            && o.destination_bytes_read == 324 && o.source_bytes_read == 0)
}

#[test]
fn stale_marker_observation_sensitivity() {
    let root = Path::new("/owned-fixture");
    let valid = Observation {
        root: root.to_owned(),
        client: 1,
        phase: "second-ordinary-start".into(),
        mode: VerificationMode::Cached,
        guarded: true,
        completed: 7,
        pending: 0,
        conflicting: vec![],
        cached: 0,
        destination_bytes_read: 324,
        source_bytes_read: 0,
    };
    assert!(observation_matches(&[valid.clone()], root));
    assert!(!observation_matches(&[], root));
    assert!(!observation_matches(&[valid.clone(), valid.clone()], root));
    let mut bad = valid.clone();
    bad.root = "other-root".into();
    assert!(!observation_matches(&[bad], root));
    let mut bad = valid.clone();
    bad.client = 2;
    assert!(!observation_matches(&[bad], root));
    let mut bad = valid.clone();
    bad.phase = "baseline".into();
    assert!(!observation_matches(&[bad], root));
    let mut bad = valid.clone();
    bad.mode = VerificationMode::Full;
    assert!(!observation_matches(&[bad], root));
    let mut bad = valid.clone();
    bad.guarded = false;
    assert!(!observation_matches(&[bad], root));
    let mut bad = valid.clone();
    bad.cached = 7;
    bad.destination_bytes_read = 216;
    assert!(!observation_matches(&[bad], root));
    println!("OWNERSHIP_OBSERVER_SENSITIVITY missing duplicate root client phase mode guard cached7/destination216 rejected");
}

fn held(
    d: &QumaDirs,
    guard: &crate::headless::exclusions::PreparationGuard,
    id: &str,
    phase: &str,
) {
    guard.validate(d, 1).unwrap();
    let busy = PolicyOperationGuard::acquire(d, 1).expect_err("contender acquired held guard");
    assert!(busy.to_string().contains("busy"));
    assert!(
        busy.chain().any(|e| e
            .downcast_ref::<std::fs::TryLockError>()
            .is_some_and(|error| matches!(error, std::fs::TryLockError::WouldBlock))),
        "not typed Busy: {busy:#}"
    );
    println!("OWNERSHIP_GUARD_HELD id={id} phase={phase} contender=busy");
}

fn source_ids(d: &QumaDirs) -> [(u64, u64); 3] {
    [d.spt_server.clone(), d.mod_overlay(), d.runtime_upper()].map(|p| {
        let m = std::fs::symlink_metadata(p).unwrap();
        assert!(m.is_dir() && !m.file_type().is_symlink());
        (m.dev(), m.ino())
    })
}

fn receipt(d: &QumaDirs) -> std::path::PathBuf {
    d.root.join("headless-policy/client-1/preparation.json")
}
fn seed_private(d: &QumaDirs, id: &str) {
    let baseline = CASES.iter().find(|case| case.0 == id).unwrap().1;
    for (name, bytes, _) in OUTPUT {
        if id == "matching-unowned-never-adds-path-authority" && name != OUTPUT[2].0 {
            continue;
        }
        if !baseline
            && id != "differing-unowned-plugin-no-overwrite"
            && id != "existing-custom-published-default-preserved"
            && id != "matching-unowned-never-adds-path-authority"
        {
            continue;
        }
        let bytes: &[u8] =
            if id == "existing-custom-published-default-preserved" && name == OUTPUT[0].0 {
                CUSTOM
            } else if id == "differing-unowned-plugin-no-overwrite" && name == OUTPUT[2].0 {
                b"edit-only\n"
            } else {
                bytes.as_bytes()
            };
        let p = d.headless_upper(1).join(name);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, bytes).unwrap();
    }
}

async fn run_case(f: Fixture, id: &str) {
    let mut server = OwnedManifest::start();
    let result = std::panic::AssertUnwindSafe(async {
        let mut config = crate::config::Config::default();
        config.server_host = Some("127.0.0.1".into());
        config.server_port = Some(server.port);
        config.save(&f.dirs.config_path()).unwrap();
        let spt = crate::spt::server::SptClient::new("127.0.0.1", server.port).unwrap();
        let guard = crate::headless::exclusions::test_support::preparation_guard(&f.dirs, 1).unwrap();
        held(&f.dirs, &guard, id, "before-setup");
        seed(&f.dirs);
        let queued = f.dirs.root.join("queue/queued.txt");
        std::fs::create_dir_all(queued.parent().unwrap()).unwrap();
        std::fs::write(queued, b"queued sentinel\n").unwrap();
        let policy = PolicySnapshot::load(&f.db.lock()).unwrap();
        super::super::super::reconcile_private_overlay(&f.dirs, &policy, 1, &guard).unwrap();
        let baseline = CASES.iter().find(|c| c.0 == id).unwrap().1;
        let positive = CASES.iter().find(|c| c.0 == id).unwrap().2;
        seed_private(&f.dirs, id);
        let initial_inode = if id == "matching-unowned-never-adds-path-authority" || id == "differing-unowned-plugin-no-overwrite" {
            Some(std::fs::metadata(f.dirs.headless_upper(1).join(OUTPUT[2].0)).unwrap().ino())
        } else if id == "existing-custom-published-default-preserved" {
            Some(std::fs::metadata(f.dirs.headless_upper(1).join(OUTPUT[0].0)).unwrap().ino())
        } else { None };
        if baseline {
            lifecycle::start_locked(&f.manager, &f.dirs, &spt, &f.db, 1, guard.clone()).await.unwrap();
            assert_eq!(server.requests.load(Ordering::SeqCst), 1);
            super::assert_request_time(&f.dirs);
            guard.validate(&f.dirs, 1).unwrap();
            f.manager.stop("fika-headless-1").await.unwrap();
            guard.validate(&f.dirs, 1).unwrap();
            match id {
                "verified-unowned-refuses-later-publication-replacement" => std::fs::write(f.dirs.spt_server.join(OUTPUT[2].0), b"new-base!\n").unwrap(),
                "old-receipt-version-private-edit" | "stale-upper-receipt-private-edit" | "stale-inventory-receipt-private-edit" => {
                    std::fs::write(f.dirs.headless_upper(1).join(OUTPUT[2].0), b"edit-only\n").unwrap();
                    let mut r: serde_json::Value = serde_json::from_slice(&std::fs::read(receipt(&f.dirs)).unwrap()).unwrap();
                    match id {
                        "old-receipt-version-private-edit" => r["version"] = 1.into(),
                        "stale-upper-receipt-private-edit" => {
                            let upper = std::fs::metadata(f.dirs.headless_upper(1)).unwrap().ino();
                            r["upper_ino"] = (upper ^ 1).into();
                        },
                        _ => r["inventory"] = "0000000000000000000000000000000000000000000000000000000000000000".into(),
                    }
                    std::fs::write(receipt(&f.dirs), serde_json::to_vec(&r).unwrap()).unwrap();
                },
                "malformed-receipt-preserved" => std::fs::write(receipt(&f.dirs), b"{\"version\":2,").unwrap(),
                "stale-marker-valid-bytes-real-reverification" => {
                    let mut r: serde_json::Value = serde_json::from_slice(&std::fs::read(receipt(&f.dirs)).unwrap()).unwrap();
                    r["version"] = 1.into();
                    std::fs::write(receipt(&f.dirs), serde_json::to_vec(&r).unwrap()).unwrap();
                },
                _ => unreachable!(),
            }
        }
        held(&f.dirs, &guard, id, "before-attempt");
        let roots_before = source_ids(&f.dirs);
        let before = protected_snapshot(&f.dirs);
        let before_trace = trace(&f.dirs);
        let before_https = server.requests.load(Ordering::SeqCst);
        let prior_receipt = std::fs::read(receipt(&f.dirs)).ok();
        let prior_journal = std::fs::read(f.dirs.root.join("headless-policy/client-1/journal.json")).unwrap();
        let preserved: Vec<_> = PRESERVED.iter().map(|(p, _)| {
            let p = preserved_path(&f.dirs, p);
            let m = std::fs::symlink_metadata(&p).unwrap();
            (p.clone(), m.dev(), m.ino(), m.mode(), std::fs::read(p).unwrap())
        }).collect();
        if id == "stale-marker-valid-bytes-real-reverification" {
            success_observer::arm(&f.dirs.root, 1, "second-ordinary-start");
        }
        let outcome = lifecycle::start_locked(&f.manager, &f.dirs, &spt, &f.db, 1, guard.clone()).await;
        held(&f.dirs, &guard, id, "after-outcome");
        let delta = &trace(&f.dirs)[before_trace.len()..];
        let actual_https = server.requests.load(Ordering::SeqCst) - before_https;
        assert_eq!(actual_https, 1, "one fresh manifest per ordinary attempt");
        assert!(delta.iter().all(|s| s == "GET /containers/fika-headless-1/json HTTP/1.1" || s == "POST /containers/fika-headless-1/start HTTP/1.1"));
        assert_eq!(delta.iter().filter(|s| s.contains("/start")).count(), usize::from(positive));
        assert_eq!(source_ids(&f.dirs), roots_before, "shared publication root replaced");
        let journal_left: serde_json::Value = serde_json::from_slice(&std::fs::read(f.dirs.root.join("headless-policy/client-1/journal.json")).unwrap()).unwrap();
        let journal_right: serde_json::Value = serde_json::from_slice(&prior_journal).unwrap();
        assert_eq!(journal_left["entries"], journal_right["entries"], "path authority changed");
        for (p, dev, ino, mode, bytes) in &preserved {
            let m = std::fs::symlink_metadata(p).unwrap();
            assert_eq!((m.dev(), m.ino(), m.mode()), (*dev, *ino, *mode), "protected identity {p:?}");
            assert_eq!(std::fs::read(p).unwrap(), *bytes, "protected bytes {p:?}");
        }
        if positive {
            outcome.unwrap_or_else(|e| panic!("{id} ordinary start refused: {e:#}"));
            assert_request_time(&f.dirs, &format!("{PREFIX}{id}"), baseline);
            if id == "stale-marker-valid-bytes-real-reverification" {
                let reports = success_observer::drain();
                assert!(observation_matches(&reports, &f.dirs.root), "actual stale report {reports:?}");
                println!("OWNERSHIP_STALE_REPORT id={id} observation={:?}", reports[0]);
            }
        } else {
            let error = format!("{:#}", outcome.expect_err("conflicting ordinary start succeeded"));
            assert!(error.contains(if id == "malformed-receipt-preserved" { "invalid preparation receipt" } else { "conflicting published files" }), "{id}: {error}");
            assert_eq!(protected_snapshot(&f.dirs), before, "refusal changed protected state");
            assert_eq!(std::fs::read(receipt(&f.dirs)).ok(), prior_receipt, "refusal replaced receipt");
            println!("OWNERSHIP_ERROR id={id} error={error}");
        }
        if let Some(inode) = initial_inode {
            let path = if id == "existing-custom-published-default-preserved" { OUTPUT[0].0 } else { OUTPUT[2].0 };
            assert_eq!(std::fs::metadata(f.dirs.headless_upper(1).join(path)).unwrap().ino(), inode, "unowned inode replaced");
        }
        held(&f.dirs, &guard, id, "before-release");
        println!("OWNERSHIP_WITNESS id={id} kind={} baseline_start={} stop={} attempt_start={} baseline_https={} attempt_https={} receipt={} roots_before={roots_before:?} roots_after={:?} preserved={} trace={:?} served={:?}",
            if positive { "positive" } else { "refusal" }, usize::from(baseline), usize::from(baseline), usize::from(positive), usize::from(baseline), actual_https,
            if positive { "complete-v2" } else if prior_receipt.is_some() { "preserved" } else { "absent" }, source_ids(&f.dirs), preserved.len(), trace(&f.dirs), server.served.lock().unwrap());
    }).catch_unwind().await;
    if id == "stale-marker-valid-bytes-real-reverification" && result.is_err() {
        success_observer::disarm_after_panic();
    }
    let join = server.stop_join();
    let closed = std::net::TcpStream::connect(("127.0.0.1", server.port)).is_err();
    println!(
        "OWNERSHIP_HTTPS_CLEANUP id={id} joined={} closed={closed}",
        join.is_ok()
    );
    assert!(join.is_ok() && closed, "ownership HTTPS cleanup failed");
    if let Err(panic) = result {
        std::panic::resume_unwind(panic);
    }
}

pub(crate) fn assert_request_time(d: &QumaDirs, case: &str, second: bool) {
    let id = case.strip_prefix(PREFIX).expect("ownership start prefix");
    assert!(CASES.iter().any(|c| c.0 == id));
    if id == "stale-marker-valid-bytes-real-reverification" && second {
        let observed = success_observer::read_owned(&d.root, 1, "second-ordinary-start");
        assert!(
            observation_matches(&observed, &d.root),
            "actual guarded report absent before second Docker start: {observed:?}"
        );
    }
    let upper = d.headless_upper(1);
    let journal: serde_json::Value = serde_json::from_slice(
        &std::fs::read(d.root.join("headless-policy/client-1/journal.json")).unwrap(),
    )
    .unwrap();
    assert!(matches!(journal["version"].as_u64(), Some(3 | 4)));
    assert!(
        journal["entries"].as_object().unwrap().is_empty(),
        "matching unowned bytes adopted path authority"
    );
    let receipt: serde_json::Value = serde_json::from_slice(
        &std::fs::read(d.root.join("headless-policy/client-1/preparation.json")).unwrap(),
    )
    .unwrap();
    let meta = std::fs::metadata(&upper).unwrap();
    assert_eq!(receipt["version"], 2);
    assert_eq!(receipt["inventory"], super::INVENTORY);
    assert_eq!(receipt["upper_dev"], meta.dev());
    assert_eq!(receipt["upper_ino"], meta.ino());
    let entries = receipt["files"].as_object().unwrap();
    assert_eq!(entries.len(), 7);
    let expected: BTreeMap<_, _> = OUTPUT.iter().map(|(name, _, _)| (*name, ())).collect();
    assert_eq!(
        entries.keys().map(String::as_str).collect::<Vec<_>>(),
        expected.keys().copied().collect::<Vec<_>>()
    );
    for (name, source, hash) in OUTPUT {
        let bytes = if id == "existing-custom-published-default-preserved" && name == OUTPUT[0].0 {
            CUSTOM
        } else {
            source.as_bytes()
        };
        let digest = if id == "existing-custom-published-default-preserved" && name == OUTPUT[0].0 {
            CUSTOM_HASH
        } else {
            hash
        };
        let path = upper.join(name);
        let m = std::fs::symlink_metadata(&path).unwrap();
        assert!(m.is_file() && !m.file_type().is_symlink());
        assert_eq!(std::fs::read(path).unwrap(), bytes);
        assert_eq!(format!("{:x}", sha2::Sha256::digest(bytes)), digest);
        assert_eq!(entries[name]["digest"], digest);
        assert_eq!(entries[name]["size"], bytes.len());
        assert_eq!(entries[name]["dev"], m.dev());
        assert_eq!(entries[name]["ino"], m.ino());
        let mut sampled = sha2::Sha256::new();
        for _ in 0..2 {
            sampled.update(0u64.to_le_bytes());
            sampled.update(bytes);
        }
        assert_eq!(entries[name]["sample"], format!("{:x}", sampled.finalize()));
        assert_eq!(entries[name]["mtime"], m.mtime());
        assert_eq!(entries[name]["mtime_nsec"], m.mtime_nsec());
        assert_eq!(entries[name]["ctime"], m.ctime());
        assert_eq!(entries[name]["ctime_nsec"], m.ctime_nsec());
    }
    for (name, bytes) in PRESERVED {
        assert_eq!(std::fs::read(preserved_path(d, name)).unwrap(), bytes);
    }
    assert_eq!(
        std::fs::read(d.root.join("queue/queued.txt")).unwrap(),
        b"queued sentinel\n"
    );
}

pub(crate) fn assert_child(case: &str, output: &str, lines: &[String]) {
    let id = case.strip_prefix(PREFIX).unwrap();
    let &(.., baseline, positive) = CASES.iter().find(|c| c.0 == id).unwrap();
    assert_eq!(output.matches("OWNERSHIP_WITNESS id=").count(), 1);
    assert!(output.contains(&format!("OWNERSHIP_WITNESS id={id} ")));
    assert_eq!(
        output
            .matches(&format!("OWNERSHIP_GUARD_HELD id={id} "))
            .count(),
        4
    );
    assert!(output.contains(&format!(
        "OWNERSHIP_HTTPS_CLEANUP id={id} joined=true closed=true"
    )));
    assert_eq!(
        lines.iter().filter(|line| line.contains("/start")).count(),
        usize::from(baseline) + usize::from(positive)
    );
    assert_eq!(
        lines.iter().filter(|line| line.contains("/stop")).count(),
        usize::from(baseline)
    );
    assert!(lines.iter().all(
        |line| line == "GET /containers/fika-headless-1/json HTTP/1.1"
            || line == "POST /containers/fika-headless-1/start HTTP/1.1"
            || line == "POST /containers/fika-headless-1/stop?t=1 HTTP/1.1"
    ));
}
