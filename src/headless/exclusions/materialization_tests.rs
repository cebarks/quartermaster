//! Behavioral packets: real preparation is the only ownership producer.
#![allow(clippy::unwrap_used)]

mod batch_preflight;
pub(super) mod native_batch;
mod obsolete_proof;

use super::{
    lifecycle, runtime, test_support, PolicyOperationGuard, PolicySnapshot, PreparationGuard,
};
use crate::{dirs::QumaDirs, spt::server::SptClient};
use serde_json::Value;
use std::{
    collections::BTreeMap,
    os::{fd::AsRawFd, unix::fs::MetadataExt},
    path::{Path, PathBuf},
};

const REL: &str = "BepInEx/plugins/PublicationLifecycle.dll";
const TOKEN: &std::ffi::CStr = c"user.quma.materialization.v1";
const GENERATION: &std::ffi::CStr = c"user.quma.overlay-generation.v1";
const ONE: &[u8] = b"revision-one";
const TWO: &[u8] = b"revision-two";

fn write(path: &Path, bytes: &[u8]) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, bytes).unwrap();
}

fn state(dirs: &QumaDirs, leaf: &str) -> PathBuf {
    dirs.root.join("headless-policy/client-1").join(leaf)
}

fn journal(dirs: &QumaDirs) -> Value {
    serde_json::from_slice(&std::fs::read(state(dirs, "journal.json")).unwrap()).unwrap()
}

fn xattr(path: &Path, name: &std::ffi::CStr) -> Option<Vec<u8>> {
    let file = std::fs::File::open(path).unwrap();
    let mut bytes = [0u8; 256];
    let size = unsafe {
        libc::fgetxattr(
            file.as_raw_fd(),
            name.as_ptr(),
            bytes.as_mut_ptr().cast(),
            bytes.len(),
        )
    };
    if size < 0 {
        let error = std::io::Error::last_os_error();
        assert_eq!(
            error.raw_os_error(),
            Some(libc::ENODATA),
            "xattr unavailable: {error}"
        );
        None
    } else {
        Some(bytes[..size as usize].to_vec())
    }
}

fn revoke(path: &Path, name: &std::ffi::CStr, replace: bool) {
    let old = xattr(path, name).expect("production did not create the proof to revoke");
    assert_eq!(old.len(), 67, "malformed production proof");
    assert!(old.starts_with(b"v1:"));
    let file = std::fs::File::open(path).unwrap();
    let rc = if replace {
        // Change an actual production-issued token, never invent an owned generation.
        let mut changed = old.clone();
        changed[3] = if changed[3] == b'0' { b'1' } else { b'0' };
        unsafe {
            libc::fsetxattr(
                file.as_raw_fd(),
                name.as_ptr(),
                changed.as_ptr().cast(),
                changed.len(),
                libc::XATTR_REPLACE,
            )
        }
    } else {
        unsafe { libc::fremovexattr(file.as_raw_fd(), name.as_ptr()) }
    };
    assert_eq!(
        rc,
        0,
        "proof revocation failed: {}",
        std::io::Error::last_os_error()
    );
    assert_ne!(xattr(path, name), Some(old));
}

// Leave OwnedPayload's field spelling private. Check that the actual record
// binds every independently observed proof value, not a mirrored serializer.
fn contains_value(value: &Value, expected: &Value) -> bool {
    value == expected
        || match value {
            Value::Object(fields) => fields.values().any(|v| contains_value(v, expected)),
            Value::Array(items) => items.iter().any(|v| contains_value(v, expected)),
            _ => false,
        }
}

fn assert_owned(dirs: &QumaDirs, bytes: &[u8]) {
    assert_owned_path(dirs, REL, bytes);
}

fn assert_owned_path(dirs: &QumaDirs, relative: &str, bytes: &[u8]) {
    use sha2::Digest;
    let path = dirs.headless_upper(1).join(relative);
    assert_eq!(std::fs::read(&path).unwrap(), bytes);
    let j = journal(dirs);
    assert_eq!(
        j["version"], 4,
        "new private placement has no ownership envelope"
    );
    let record = &j["materializations"];
    assert_eq!(record["version"], 1, "missing materialization record");
    let payload = &record["files"][relative];
    assert!(
        payload.is_object(),
        "newly created DLL has no positive creation record"
    );
    let token = xattr(&path, TOKEN).expect("created DLL has no file-attached ownership token");
    let token = std::str::from_utf8(&token).unwrap();
    assert_eq!(token.len(), 67);
    assert!(token.starts_with("v1:"));
    assert!(token.as_bytes()[3..]
        .iter()
        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(b)));
    let metadata = std::fs::symlink_metadata(&path).unwrap();
    assert!(
        metadata.file_type().is_file(),
        "placement is not a regular file"
    );
    assert_eq!(metadata.nlink(), 1, "placement aliases another file");
    for expected in [
        serde_json::json!(metadata.dev()),
        serde_json::json!(metadata.ino()),
        serde_json::json!(12),
        serde_json::json!(format!("{:x}", sha2::Sha256::digest(bytes))),
        serde_json::json!(token),
    ] {
        assert!(
            contains_value(payload, &expected),
            "creation record omits actual file evidence {expected}: {payload}"
        );
    }
    for (path, identity, field) in [
        (dirs.headless_upper(1), "upper", "upper_proof"),
        (dirs.headless_overlay(1), "overlay", "overlay_proof"),
    ] {
        let proof = xattr(&path, GENERATION).expect("placement has no bound generation");
        assert_eq!(j["generation"][field], std::str::from_utf8(&proof).unwrap());
        let metadata = std::fs::metadata(path).unwrap();
        assert_eq!(j["generation"][identity]["dev"], metadata.dev());
        assert_eq!(j["generation"][identity]["ino"], metadata.ino());
    }
}

struct Preserved {
    files: BTreeMap<PathBuf, Vec<u8>>,
    roots: Vec<(PathBuf, u64, u64)>,
}

impl Preserved {
    fn seed(dirs: &QumaDirs) -> Self {
        let files = [
            (
                dirs.headless_upper(1).join("BepInEx/config/personal.cfg"),
                b"operator config\n".as_slice(),
            ),
            (
                dirs.headless_upper(1).join("user/profiles/profile.json"),
                b"private profile\n".as_slice(),
            ),
            (
                dirs.headless_wine_prefix(1).join("user.reg"),
                b"private Wine\n".as_slice(),
            ),
            (
                dirs.headless_upper(1)
                    .join("SPT/user/cache/bundles/DEADBEEF/old.bundle"),
                b"old cached bundle\n".as_slice(),
            ),
            (
                dirs.headless_upper(1).join("BepInEx/plugins/Unrelated.dll"),
                b"unrelated plugin\n".as_slice(),
            ),
            (
                dirs.headless_base.join("base-sentinel"),
                b"private base\n".as_slice(),
            ),
            (
                dirs.headless_upper(2).join("second-client"),
                b"second private client\n".as_slice(),
            ),
            (dirs.config_path(), b"configuration sentinel\n".as_slice()),
            (
                dirs.spt_server.join("shared-sentinel"),
                b"shared server\n".as_slice(),
            ),
            (dirs.root.join("queue/queued.txt"), b"queued\n".as_slice()),
        ]
        .into_iter()
        .map(|(path, bytes)| {
            write(&path, bytes);
            (path, bytes.to_vec())
        })
        .collect();
        let roots = [
            dirs.headless_base.clone(),
            dirs.headless_overlay(1),
            dirs.headless_upper(1),
            dirs.headless_work(1),
            dirs.headless_wine_prefix(1),
            dirs.headless_upper(2),
        ]
        .into_iter()
        .map(|path| {
            let m = std::fs::metadata(&path).unwrap();
            (path, m.dev(), m.ino())
        })
        .collect();
        Self { files, roots }
    }

    fn assert_unchanged(&self) {
        for (path, bytes) in &self.files {
            assert_eq!(
                &std::fs::read(path).unwrap(),
                bytes,
                "sentinel changed: {}",
                path.display()
            );
        }
        for (path, dev, ino) in &self.roots {
            let m = std::fs::metadata(path).unwrap();
            assert_eq!(
                (m.dev(), m.ino()),
                (*dev, *ino),
                "backing replaced: {}",
                path.display()
            );
        }
    }
}

async fn prepare(f: &test_support::Fixture, spt: &SptClient, guard: &PreparationGuard) {
    let policy = PolicySnapshot::load(&f.db.lock()).unwrap();
    runtime::prepare_stopped_client(&f.manager, &f.dirs, spt, policy, 1, guard.clone())
        .await
        .unwrap();
}

async fn assert_live_requests(http: &wiremock::MockServer, count: usize) {
    let requests = http.received_requests().await.unwrap();
    assert_eq!(
        requests.len(),
        count,
        "inventory bypassed live manifest HTTP"
    );
    assert!(requests
        .iter()
        .all(|r| r.method.as_str() == "GET" && r.url.path() == "/singleplayer/bundles"));
}

#[test]
fn owned_materializations_placement_creates_positive_record() {
    // Break caught: successful new-file placement writes verification only, not ownership.
    test_support::run("headless::exclusions::materialization_tests::owned_materializations_placement_creates_positive_record",
        "diagnostic-publication-owned-placement", |f| async move {
        let (http, spt) = test_support::empty_manifest_client().await;
        let preserved = Preserved::seed(&f.dirs);
        write(&f.dirs.mod_overlay().join(REL), ONE);
        assert!(!f.dirs.headless_upper(1).join(REL).exists());
        let transition = crate::server_transition::acquire(&f.dirs).await.unwrap();
        transition.validate(&f.dirs).unwrap();
        let policy_guard = lifecycle::acquire(&f.dirs, 1).unwrap();
        let guard = PreparationGuard::from_held(&f.dirs, 1, transition.clone(), policy_guard).unwrap();
        prepare(&f, &spt, &guard).await;
        assert_live_requests(&http, 1).await;
        assert_owned(&f.dirs, ONE);
        preserved.assert_unchanged();
    });
}

#[test]
fn owned_materializations_update_uses_current_bytes() {
    // Break caught: second preparation treats our own newly copied DLL as an unknown conflict.
    test_support::run("headless::exclusions::materialization_tests::owned_materializations_update_uses_current_bytes",
        "diagnostic-publication-owned-update", |f| async move {
        let (http, spt) = test_support::empty_manifest_client().await;
        let preserved = Preserved::seed(&f.dirs);
        let source = f.dirs.mod_overlay().join(REL);
        write(&source, ONE);
        let transition = crate::server_transition::acquire(&f.dirs).await.unwrap();
        transition.validate(&f.dirs).unwrap();
        let policy_guard = lifecycle::acquire(&f.dirs, 1).unwrap();
        let guard = PreparationGuard::from_held(&f.dirs, 1, transition.clone(), policy_guard).unwrap();
        prepare(&f, &spt, &guard).await;
        assert_eq!(std::fs::read(f.dirs.headless_upper(1).join(REL)).unwrap(), ONE);
        write(&source, TWO);
        let policy = PolicySnapshot::load(&f.db.lock()).unwrap();
        let result = runtime::prepare_stopped_client(&f.manager, &f.dirs, &spt, policy, 1, guard).await;
        assert_live_requests(&http, 2).await;
        preserved.assert_unchanged();
        assert!(result.is_ok(), "owned revision replacement refused: {result:?}");
        assert_eq!(std::fs::read(f.dirs.headless_upper(1).join(REL)).unwrap(), TWO);
        assert_owned(&f.dirs, TWO);
    });
}

#[test]
fn owned_materializations_updated_client_starts_without_recreation() {
    // Break caught: an owned update cannot reach ordinary Start on the original client/backings.
    test_support::run("headless::exclusions::materialization_tests::owned_materializations_updated_client_starts_without_recreation",
        "diagnostic-publication-owned-update-start", |f| async move {
        let (http, spt) = test_support::empty_manifest_client().await;
        let preserved = Preserved::seed(&f.dirs);
        write(&f.dirs.mod_overlay().join(REL), ONE);
        let transition = crate::server_transition::acquire(&f.dirs).await.unwrap();
        transition.validate(&f.dirs).unwrap();
        let policy_guard = lifecycle::acquire(&f.dirs, 1).unwrap();
        let guard = PreparationGuard::from_held(&f.dirs, 1, transition.clone(), policy_guard).unwrap();
        prepare(&f, &spt, &guard).await;
        assert_eq!(std::fs::read(f.dirs.headless_upper(1).join(REL)).unwrap(), ONE);
        write(&f.dirs.mod_overlay().join(REL), TWO);
        let result = lifecycle::start_locked(&f.manager, &f.dirs, &spt, &f.db, 1, guard).await;
        assert_live_requests(&http, 2).await;
        preserved.assert_unchanged();
        assert!(result.is_ok(), "updated original client could not start: {result:?}");
        assert_eq!(std::fs::read(f.dirs.headless_upper(1).join(REL)).unwrap(), TWO);
        assert_owned(&f.dirs, TWO);
    });
}

#[test]
fn owned_materializations_receipt_failure_retry_reuses_created_dll_and_starts() {
    // Receipt publication must not strand genuine creation proof only in memory.
    test_support::run("headless::exclusions::materialization_tests::owned_materializations_receipt_failure_retry_reuses_created_dll_and_starts",
        "diagnostic-publication-owned-receipt-retry", |f| async move {
        let (http, spt) = test_support::empty_manifest_client().await;
        let preserved = Preserved::seed(&f.dirs);
        let source = f.dirs.mod_overlay().join(REL);
        let target = f.dirs.headless_upper(1).join(REL);
        assert!(!source.exists() && !target.exists());
        let guard = test_support::preparation_guard(&f.dirs, 1).unwrap();
        prepare(&f, &spt, &guard).await;
        drop(guard);
        assert_live_requests(&http, 1).await;
        let receipt_path = state(&f.dirs, "preparation.json");
        let prior = std::fs::read(&receipt_path).unwrap();
        let old: Value = serde_json::from_slice(&prior).unwrap();
        assert_eq!(old["version"], 2);
        assert!(old["files"][REL].is_null());

        write(&source, ONE);
        let obstruction = state(&f.dirs, "preparation.next");
        std::fs::create_dir(&obstruction).unwrap();
        let guard = test_support::preparation_guard(&f.dirs, 1).unwrap();
        let failure = lifecycle::start_locked(&f.manager, &f.dirs, &spt, &f.db, 1, guard)
            .await.expect_err("receipt obstruction allowed Start");
        assert_eq!(format!("{failure:#}"), "File exists (os error 17)",
            "failure was not the deterministic receipt publication obstruction");
        assert_eq!(failure.downcast_ref::<std::io::Error>().unwrap().raw_os_error(),
            Some(libc::EEXIST));
        assert!(std::fs::symlink_metadata(&obstruction).unwrap().file_type().is_dir());
        assert_eq!(std::fs::read(&receipt_path).unwrap(), prior);
        assert_eq!(std::fs::read(&target).unwrap(), ONE,
            "receipt failure occurred before actual final creation");
        let created = std::fs::symlink_metadata(&target).unwrap();
        assert!(created.file_type().is_file());
        assert_eq!(created.nlink(), 1);
        let published = std::fs::metadata(&source).unwrap();
        assert_ne!((created.dev(), created.ino()), (published.dev(), published.ino()));
        let token = xattr(&target, TOKEN).expect("receipt failure preceded creation proof");
        assert_eq!(token.len(), 67);
        assert!(token.starts_with(b"v1:"));
        assert_live_requests(&http, 2).await;
        let inspect = "GET /containers/fika-headless-1/json HTTP/1.1";
        let before_retry = std::fs::read_to_string(f.dirs.root.join("docker-requests.log")).unwrap();
        assert_eq!(before_retry.lines().collect::<Vec<_>>(), vec![inspect; 3],
            "failed attempt must not Start, Stop, create or replace the original client");
        preserved.assert_unchanged();

        // Remove only our directory obstruction. No proof/receipt repair or adoption.
        std::fs::remove_dir(&obstruction).unwrap();
        let guard = test_support::preparation_guard(&f.dirs, 1).unwrap();
        let result = lifecycle::start_locked(&f.manager, &f.dirs, &spt, &f.db, 1, guard).await;
        assert_live_requests(&http, 3).await;
        preserved.assert_unchanged();
        assert!(result.is_ok(), "genuine created DLL could not retry after receipt failure: {result:?}");
        let reused = std::fs::symlink_metadata(&target).unwrap();
        assert_eq!((reused.dev(), reused.ino()), (created.dev(), created.ino()),
            "retry recopied/replaced the already-created DLL");
        assert_eq!(xattr(&target, TOKEN), Some(token));
        assert_eq!(std::fs::read(&source).unwrap(), ONE);
        assert_owned(&f.dirs, ONE);
        let current: Value = serde_json::from_slice(&std::fs::read(&receipt_path).unwrap()).unwrap();
        assert_eq!(current["version"], 2);
        assert_ne!(current["inventory"], old["inventory"], "retry retained stale inventory");
        assert_eq!(current["upper_dev"], std::fs::metadata(f.dirs.headless_upper(1)).unwrap().dev());
        assert_eq!(current["upper_ino"], std::fs::metadata(f.dirs.headless_upper(1)).unwrap().ino());
        use sha2::Digest;
        let evidence = &current["files"][REL];
        assert_eq!(evidence["digest"], format!("{:x}", sha2::Sha256::digest(ONE)));
        assert_eq!(evidence["size"], ONE.len());
        assert_eq!(evidence["dev"], created.dev());
        assert_eq!(evidence["ino"], created.ino());
        assert_eq!(current["files"].as_object().unwrap().len(), old["files"].as_object().unwrap().len() + 1);
        assert!(!obstruction.exists());
        let trace = std::fs::read_to_string(f.dirs.root.join("docker-requests.log")).unwrap();
        let mut expected = vec![inspect; 5];
        expected.push("POST /containers/fika-headless-1/start HTTP/1.1");
        assert_eq!(trace.lines().collect::<Vec<_>>(), expected);
    });
}

#[test]
fn owned_materializations_v2_equal_copy_is_not_adopted() {
    // Break caught: equal pre-existing operator bytes are stamped as creation-owned.
    test_support::run("headless::exclusions::materialization_tests::owned_materializations_v2_equal_copy_is_not_adopted",
        "diagnostic-publication-owned-v2-equal", |f| async move {
        let (http, spt) = test_support::empty_manifest_client().await;
        let preserved = Preserved::seed(&f.dirs);
        let target = f.dirs.headless_upper(1).join(REL);
        write(&f.dirs.mod_overlay().join(REL), ONE);
        write(&target, ONE);
        assert_eq!(xattr(&target, TOKEN), None);
        let before = std::fs::metadata(&target).unwrap();
        let transition = crate::server_transition::acquire(&f.dirs).await.unwrap();
        transition.validate(&f.dirs).unwrap();
        let policy_guard = lifecycle::acquire(&f.dirs, 1).unwrap();
        let guard = PreparationGuard::from_held(&f.dirs, 1, transition.clone(), policy_guard).unwrap();
        prepare(&f, &spt, &guard).await;
        assert_live_requests(&http, 1).await;
        let receipt: Value = serde_json::from_slice(&std::fs::read(state(&f.dirs, "preparation.json")).unwrap()).unwrap();
        assert_eq!(receipt["version"], 2);
        assert!(receipt["files"][REL].is_object(), "equal file was not actually verified");
        assert!(journal(&f.dirs)["materializations"]["files"][REL].is_null());
        assert_eq!(xattr(&target, TOKEN), None, "verification manufactured ownership");
        let after = std::fs::metadata(&target).unwrap();
        assert_eq!((after.dev(), after.ino()), (before.dev(), before.ino()));
        assert_eq!(std::fs::read(target).unwrap(), ONE);
        preserved.assert_unchanged();
    });
}

#[test]
fn owned_materializations_v2_obsolete_copy_refuses_start() {
    // Break caught: a previously verified but unowned obsolete DLL silently survives into Start.
    test_support::run("headless::exclusions::materialization_tests::owned_materializations_v2_obsolete_copy_refuses_start",
        "diagnostic-publication-owned-v2-obsolete", |f| async move {
        let (http, spt) = test_support::empty_manifest_client().await;
        let preserved = Preserved::seed(&f.dirs);
        let source = f.dirs.mod_overlay().join(REL);
        let target = f.dirs.headless_upper(1).join(REL);
        write(&source, ONE);
        write(&target, ONE);
        let transition = crate::server_transition::acquire(&f.dirs).await.unwrap();
        transition.validate(&f.dirs).unwrap();
        let policy_guard = lifecycle::acquire(&f.dirs, 1).unwrap();
        let guard = PreparationGuard::from_held(&f.dirs, 1, transition.clone(), policy_guard).unwrap();
        prepare(&f, &spt, &guard).await;
        let receipt = std::fs::read(state(&f.dirs, "preparation.json")).unwrap();
        let verified: Value = serde_json::from_slice(&receipt).unwrap();
        assert_eq!(verified["version"], 2);
        assert!(verified["files"][REL].is_object());
        assert!(journal(&f.dirs)["materializations"]["files"][REL].is_null());
        assert_eq!(xattr(&target, TOKEN), None);
        let old_journal = std::fs::read(state(&f.dirs, "journal.json")).unwrap();
        std::fs::remove_file(source).unwrap();
        let result = lifecycle::start_locked(&f.manager, &f.dirs, &spt, &f.db, 1, guard).await;
        assert_live_requests(&http, 2).await;
        assert!(result.is_err(), "obsolete verification-only private DLL was allowed to Start");
        assert_eq!(std::fs::read(&target).unwrap(), ONE);
        assert_eq!(xattr(&target, TOKEN), None);
        assert_eq!(std::fs::read(state(&f.dirs, "preparation.json")).unwrap(), receipt);
        assert_eq!(std::fs::read(state(&f.dirs, "journal.json")).unwrap(), old_journal);
        preserved.assert_unchanged();
    });
}

#[test]
fn owned_materializations_v2_changed_publication_refuses_without_adoption() {
    // Break caught: a verification receipt authorizes overwriting an operator's equal copy.
    test_support::run("headless::exclusions::materialization_tests::owned_materializations_v2_changed_publication_refuses_without_adoption",
        "diagnostic-publication-owned-v2-changed", |f| async move {
        let (http, spt) = test_support::empty_manifest_client().await;
        let preserved = Preserved::seed(&f.dirs);
        let source = f.dirs.mod_overlay().join(REL);
        let target = f.dirs.headless_upper(1).join(REL);
        write(&source, ONE);
        write(&target, ONE);
        let transition = crate::server_transition::acquire(&f.dirs).await.unwrap();
        transition.validate(&f.dirs).unwrap();
        let policy_guard = lifecycle::acquire(&f.dirs, 1).unwrap();
        let guard = PreparationGuard::from_held(&f.dirs, 1, transition.clone(), policy_guard).unwrap();
        prepare(&f, &spt, &guard).await;
        let receipt = std::fs::read(state(&f.dirs, "preparation.json")).unwrap();
        let verified: Value = serde_json::from_slice(&receipt).unwrap();
        assert_eq!(verified["version"], 2);
        assert!(verified["files"][REL].is_object());
        assert_eq!(xattr(&target, TOKEN), None);
        let before_journal = std::fs::read(state(&f.dirs, "journal.json")).unwrap();
        write(&source, TWO);
        let result = lifecycle::start_locked(&f.manager, &f.dirs, &spt, &f.db, 1, guard).await;
        assert_live_requests(&http, 2).await;
        assert!(result.is_err(), "verification-only copy was overwritten/adopted");
        assert_eq!(std::fs::read(&target).unwrap(), ONE);
        assert_eq!(xattr(&target, TOKEN), None);
        assert_eq!(std::fs::read(state(&f.dirs, "preparation.json")).unwrap(), receipt);
        assert_eq!(std::fs::read(state(&f.dirs, "journal.json")).unwrap(), before_journal);
        preserved.assert_unchanged();
    });
}

#[test]
fn owned_materializations_modified_owned_copy_refuses_without_overwrite() {
    // Break caught: a valid old creation record authorizes overwriting later operator edits.
    test_support::run("headless::exclusions::materialization_tests::owned_materializations_modified_owned_copy_refuses_without_overwrite",
        "diagnostic-publication-owned-modified-copy", |f| async move {
        let (http, spt) = test_support::empty_manifest_client().await;
        let preserved = Preserved::seed(&f.dirs);
        let source = f.dirs.mod_overlay().join(REL);
        let target = f.dirs.headless_upper(1).join(REL);
        write(&source, ONE);
        let transition = crate::server_transition::acquire(&f.dirs).await.unwrap();
        transition.validate(&f.dirs).unwrap();
        let policy_guard = lifecycle::acquire(&f.dirs, 1).unwrap();
        let guard = PreparationGuard::from_held(&f.dirs, 1, transition.clone(), policy_guard).unwrap();
        prepare(&f, &spt, &guard).await;
        assert_owned(&f.dirs, ONE);
        let before_journal = std::fs::read(state(&f.dirs, "journal.json")).unwrap();
        let receipt = std::fs::read(state(&f.dirs, "preparation.json")).unwrap();
        let token = xattr(&target, TOKEN);
        write(&target, b"operator-edited-private-DLL");
        let before = std::fs::metadata(&target).unwrap();
        write(&source, TWO);
        let result = lifecycle::start_locked(&f.manager, &f.dirs, &spt, &f.db, 1, guard).await;
        assert_live_requests(&http, 2).await;
        assert!(result.is_err(), "modified owned private copy was overwritten");
        assert_eq!(std::fs::read(&target).unwrap(), b"operator-edited-private-DLL");
        let after = std::fs::metadata(&target).unwrap();
        assert_eq!((after.dev(), after.ino()), (before.dev(), before.ino()));
        assert_eq!(xattr(&target, TOKEN), token);
        assert_eq!(std::fs::read(state(&f.dirs, "journal.json")).unwrap(), before_journal);
        assert_eq!(std::fs::read(state(&f.dirs, "preparation.json")).unwrap(), receipt);
        preserved.assert_unchanged();
    });
}

#[derive(Clone, Copy)]
enum ProofLoss {
    MissingToken,
    ChangedToken,
    MissingRecord,
    MissingEntry,
    MissingGeneration,
    ChangedGeneration,
    ReplacedUpper,
}

fn proof_loss(name: &str, case: &str, loss: ProofLoss) {
    test_support::run(name, case, |f| async move {
        let (http, spt) = test_support::empty_manifest_client().await;
        let preserved = Preserved::seed(&f.dirs);
        write(&f.dirs.mod_overlay().join(REL), ONE);
        let transition = crate::server_transition::acquire(&f.dirs).await.unwrap();
        transition.validate(&f.dirs).unwrap();
        let policy_guard = lifecycle::acquire(&f.dirs, 1).unwrap();
        let guard =
            PreparationGuard::from_held(&f.dirs, 1, transition.clone(), policy_guard).unwrap();
        prepare(&f, &spt, &guard).await;
        assert_live_requests(&http, 1).await;
        // Missing first-generation ownership is intentional baseline RED, before injection.
        assert_owned(&f.dirs, ONE);
        let target = f.dirs.headless_upper(1).join(REL);
        let mut retained_upper = None;
        match loss {
            ProofLoss::MissingToken => revoke(&target, TOKEN, false),
            ProofLoss::ChangedToken => revoke(&target, TOKEN, true),
            ProofLoss::MissingRecord | ProofLoss::MissingEntry => {
                let mut j = journal(&f.dirs);
                if matches!(loss, ProofLoss::MissingRecord) {
                    j.as_object_mut()
                        .unwrap()
                        .remove("materializations")
                        .unwrap();
                } else {
                    j["materializations"]["files"]
                        .as_object_mut()
                        .unwrap()
                        .remove(REL)
                        .unwrap();
                    write(&f.dirs.mod_overlay().join(REL), TWO);
                }
                std::fs::write(
                    state(&f.dirs, "journal.json"),
                    serde_json::to_vec(&j).unwrap(),
                )
                .unwrap();
            }
            ProofLoss::MissingGeneration => revoke(&f.dirs.headless_upper(1), GENERATION, false),
            ProofLoss::ChangedGeneration => revoke(&f.dirs.headless_upper(1), GENERATION, true),
            ProofLoss::ReplacedUpper => {
                let old = f.dirs.root.join("retained-original-upper");
                std::fs::rename(f.dirs.headless_upper(1), &old).unwrap();
                write(&target, ONE);
                assert_eq!(xattr(&f.dirs.headless_upper(1), GENERATION), None);
                retained_upper = Some(old);
            }
        }
        let before_journal = std::fs::read(state(&f.dirs, "journal.json")).unwrap();
        let before_receipt = std::fs::read(state(&f.dirs, "preparation.json")).unwrap();
        let token = xattr(&target, TOKEN);
        let identity = std::fs::metadata(&target).unwrap();
        let generation = xattr(&f.dirs.headless_upper(1), GENERATION);
        let result = lifecycle::start_locked(&f.manager, &f.dirs, &spt, &f.db, 1, guard).await;
        assert!(
            result.is_err(),
            "missing/changed creation proof was repaired or adopted"
        );
        assert_eq!(std::fs::read(&target).unwrap(), ONE);
        assert_eq!(xattr(&target, TOKEN), token, "file proof repaired");
        let after = std::fs::metadata(&target).unwrap();
        assert_eq!(
            (after.dev(), after.ino()),
            (identity.dev(), identity.ino()),
            "unproven file replaced"
        );
        assert_eq!(
            xattr(&f.dirs.headless_upper(1), GENERATION),
            generation,
            "generation rebound"
        );
        assert_eq!(
            std::fs::read(state(&f.dirs, "journal.json")).unwrap(),
            before_journal
        );
        assert_eq!(
            std::fs::read(state(&f.dirs, "preparation.json")).unwrap(),
            before_receipt
        );
        if let Some(old) = retained_upper {
            // Restore only fixture names after checking refusal, so all sentinels
            // and original backing identities can still be checked independently.
            assert_eq!(std::fs::read(old.join(REL)).unwrap(), ONE);
            std::fs::remove_file(&target).unwrap();
            std::fs::remove_dir(target.parent().unwrap()).unwrap();
            std::fs::remove_dir(f.dirs.headless_upper(1).join("BepInEx")).unwrap();
            std::fs::remove_dir(f.dirs.headless_upper(1)).unwrap();
            std::fs::rename(old, f.dirs.headless_upper(1)).unwrap();
        }
        preserved.assert_unchanged();
    });
}

macro_rules! proof_loss_test {
    ($test:ident, $case:literal, $loss:ident) => {
        #[test]
        fn $test() {
            // Break caught: an established creation authority is repaired after real evidence loss.
            proof_loss(
                concat!(
                    "headless::exclusions::materialization_tests::",
                    stringify!($test)
                ),
                $case,
                ProofLoss::$loss,
            );
        }
    };
}
proof_loss_test!(
    owned_materializations_missing_token_refuses,
    "diagnostic-publication-owned-missing-token",
    MissingToken
);
proof_loss_test!(
    owned_materializations_changed_token_refuses,
    "diagnostic-publication-owned-changed-token",
    ChangedToken
);
proof_loss_test!(
    owned_materializations_missing_record_refuses,
    "diagnostic-publication-owned-missing-record",
    MissingRecord
);
proof_loss_test!(
    owned_materializations_missing_entry_refuses,
    "diagnostic-publication-owned-missing-entry",
    MissingEntry
);
proof_loss_test!(
    owned_materializations_missing_generation_refuses,
    "diagnostic-publication-owned-missing-generation",
    MissingGeneration
);
proof_loss_test!(
    owned_materializations_changed_generation_refuses,
    "diagnostic-publication-owned-changed-generation",
    ChangedGeneration
);
proof_loss_test!(
    owned_materializations_replaced_upper_refuses,
    "diagnostic-publication-owned-replaced-upper",
    ReplacedUpper
);

#[test]
fn owned_materializations_unrelated_private_file_does_not_block_start() {
    // Break caught: absence from inventory is mistaken for authority over any unrelated private DLL.
    test_support::run("headless::exclusions::materialization_tests::owned_materializations_unrelated_private_file_does_not_block_start",
        "diagnostic-publication-owned-unrelated-start", |f| async move {
        let (http, spt) = test_support::empty_manifest_client().await;
        let preserved = Preserved::seed(&f.dirs);
        let transition = crate::server_transition::acquire(&f.dirs).await.unwrap();
        transition.validate(&f.dirs).unwrap();
        let policy_guard = lifecycle::acquire(&f.dirs, 1).unwrap();
        let guard = PreparationGuard::from_held(&f.dirs, 1, transition.clone(), policy_guard).unwrap();
        lifecycle::start_locked(&f.manager, &f.dirs, &spt, &f.db, 1, guard).await.unwrap();
        assert_live_requests(&http, 1).await;
        assert_eq!(xattr(&f.dirs.headless_upper(1).join("BepInEx/plugins/Unrelated.dll"), TOKEN), None);
        preserved.assert_unchanged();
    });
}

#[test]
fn owned_materializations_config_seed_and_old_cache_are_not_synchronized() {
    // Break caught: synchronization overwrites operator configuration or garbage-collects bundle caches.
    test_support::run("headless::exclusions::materialization_tests::owned_materializations_config_seed_and_old_cache_are_not_synchronized",
        "diagnostic-publication-owned-seed-cache", |f| async move {
        let (http, spt) = test_support::empty_manifest_client().await;
        let preserved = Preserved::seed(&f.dirs);
        let source = f.dirs.mod_overlay().join("BepInEx/config/personal.cfg");
        write(&source, b"published default one\n");
        let transition = crate::server_transition::acquire(&f.dirs).await.unwrap();
        transition.validate(&f.dirs).unwrap();
        let policy_guard = lifecycle::acquire(&f.dirs, 1).unwrap();
        let guard = PreparationGuard::from_held(&f.dirs, 1, transition.clone(), policy_guard).unwrap();
        prepare(&f, &spt, &guard).await;
        write(&source, b"published default two\n");
        prepare(&f, &spt, &guard).await;
        std::fs::remove_file(&source).unwrap();
        prepare(&f, &spt, &guard).await;
        assert_live_requests(&http, 3).await;
        assert!(journal(&f.dirs)["materializations"]["files"]["BepInEx/config/personal.cfg"].is_null());
        assert_eq!(xattr(&f.dirs.headless_upper(1).join("BepInEx/config/personal.cfg"), TOKEN), None);
        preserved.assert_unchanged();
    });
}

/// Move the real root's T/P into preparation authority. Aborting this caller
/// drops every caller-owned copy; only actual workers can retain the capability.
async fn stopped_start_root(f: test_support::Fixture, spt: SptClient) -> anyhow::Result<()> {
    let transition = crate::server_transition::acquire(&f.dirs).await?;
    let policy = lifecycle::acquire(&f.dirs, 1)?;
    let guard = PreparationGuard::from_held(&f.dirs, 1, transition, policy)?;
    let outcome = lifecycle::start_locked(&f.manager, &f.dirs, &spt, &f.db, 1, guard.clone()).await;
    guard.validate(&f.dirs, 1)?;
    outcome
}

#[derive(Debug, PartialEq, Eq)]
enum LeaseState {
    Busy,
    Free,
}

/// A fresh open-file description of the actual lock, not a cloned capability.
/// Only lock files are opened here, never the database inode.
fn probe_lease(path: &Path) -> std::io::Result<LeaseState> {
    use std::os::unix::fs::OpenOptionsExt;
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)?;
    let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if rc == 0 {
        // Closing our independently opened descriptor releases only our probe.
        Ok(LeaseState::Free)
    } else {
        let error = std::io::Error::last_os_error();
        if error.kind() == std::io::ErrorKind::WouldBlock {
            Ok(LeaseState::Busy)
        } else {
            Err(error)
        }
    }
}

struct AuthorityDrain {
    ready: std::sync::mpsc::Receiver<Result<(), String>>,
    release: std::sync::mpsc::Sender<()>,
    actor: std::thread::JoinHandle<std::io::Result<()>>,
}

/// Started only AFTER the paused custody claim. Fresh ordered descriptions wait
/// for real T/P owners while their executor remains live, then hold the fence
/// until the observer has captured the live Docker trace.
fn authority_drain(dirs: &QumaDirs) -> std::io::Result<AuthorityDrain> {
    use std::os::unix::fs::OpenOptionsExt;
    use std::sync::mpsc;

    fn lock(path: &Path) -> std::io::Result<std::fs::File> {
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(path)?;
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(file)
    }

    let transition_path = dirs.root.join(".quma-server-transition.lock");
    let policy_path = dirs.root.join("headless-policy/client-1.lock");
    let (ready_tx, ready) = mpsc::channel();
    let (release, release_rx) = mpsc::channel();
    let actor = std::thread::Builder::new().spawn(move || {
        let acquired = (|| -> std::io::Result<_> {
            let transition = lock(&transition_path)?;
            let policy = lock(&policy_path)?;
            Ok((transition, policy))
        })();
        match acquired {
            Ok((transition, policy)) => {
                let _ = ready_tx.send(Ok(()));
                let released = release_rx.recv();
                drop(policy);
                drop(transition);
                released.map_err(std::io::Error::other)
            }
            Err(error) => {
                let _ = ready_tx.send(Err(error.to_string()));
                Err(error)
            }
        }
    })?;
    Ok(AuthorityDrain {
        ready,
        release,
        actor,
    })
}

fn assert_no_lifecycle_mutation(dirs: &QumaDirs, inspects: usize) {
    let lines = std::fs::read_to_string(dirs.root.join("docker-requests.log")).unwrap();
    assert_eq!(
        lines.lines().count(),
        inspects,
        "late/extraneous lifecycle call: {lines}"
    );
    assert!(
        lines
            .lines()
            .all(|line| line == "GET /containers/fika-headless-1/json HTTP/1.1"),
        "cancelled/refused preparation issued lifecycle mutation: {lines}"
    );
}

fn cancelled_worker(name: &str, case: &str, commit: bool) {
    observe_cancelled_worker(name, case, commit, false);
}

fn observe_cancelled_worker(name: &str, case: &str, commit: bool, detached_control: bool) {
    test_support::run(name, case, |f| async move {
        use crate::headless::provisioning::{copy_probe, inventory_probe, worker_probe};
        use std::{
            sync::mpsc,
            time::{Duration, Instant},
        };

        let (http, spt) = test_support::empty_manifest_client().await;
        let dirs = f.dirs.clone();
        let preserved = Preserved::seed(&dirs);
        const LARGE: &str = "BepInEx/plugins/0-Cancelled.dll";
        let bytes = vec![0x5a; 192 * 1024];
        write(&dirs.mod_overlay().join(LARGE), &bytes);
        let (entered, release, resumed) = if commit {
            copy_probe::arm_observed(false)
        } else {
            inventory_probe::arm_observed()
        };
        let completed = worker_probe::arm(if commit {
            worker_probe::Phase::Commit
        } else {
            worker_probe::Phase::Inventory
        });
        let (abort_tx, abort_rx) = mpsc::channel();
        let (cancelled_tx, cancelled_rx) = mpsc::channel();
        let (shutdown_tx, shutdown_rx) = mpsc::channel();
        // This owner has no guard copies. Dropping its dedicated runtime waits
        // for detached blocking workers, so joining reaps actual work, not an
        // early Drop notification emitted before captured leases are dropped.
        let owner = std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
                .unwrap();
            let root = runtime.spawn(async move {
                if detached_control {
                    // Known-bad test caller: aborting this outer awaiter drops
                    // only the JoinHandle, leaving the inner acquiring root live.
                    tokio::spawn(stopped_start_root(f, spt)).await?
                } else {
                    stopped_start_root(f, spt).await
                }
            });
            let _ = abort_tx.send(root.abort_handle());
            let outcome = runtime.block_on(root);
            let _ = cancelled_tx.send(matches!(&outcome, Err(e) if e.is_cancelled()));
            // Keep the executor alive throughout resumed work: shutting it down
            // at cancellation could suppress a wrongly detached late Start.
            let _ = shutdown_rx.recv_timeout(Duration::from_secs(10));
            drop(runtime);
            outcome
        });

        // Record all observations first; never assert or strand a worker while
        // its bounded pause is held. The outer owned-child deadline is unchanged.
        let abort = abort_rx.recv_timeout(Duration::from_secs(5));
        let at_worker = entered.recv_timeout(Duration::from_secs(5));
        let abort_received = abort.is_ok();
        if let Ok(abort) = abort {
            abort.abort();
            drop(abort);
        }
        // Awaited outer cancellation drops caller T/P in the real feature cases.
        // The negative control deliberately leaves its inner acquiring root alive.
        let caller_gone = cancelled_rx.recv_timeout(Duration::from_secs(5));
        let still_paused = matches!(resumed.try_recv(), Err(mpsc::TryRecvError::Empty));
        let owner_waiting = !owner.is_finished();
        let transition = probe_lease(&dirs.root.join(".quma-server-transition.lock"));
        let policy = probe_lease(&dirs.root.join("headless-policy/client-1.lock"));
        println!("CUSTODY_PAUSED case={case} detached_control={detached_control} entered={at_worker:?} outer_caller_gone={caller_gone:?} still_paused={still_paused} owner_waiting={owner_waiting} transition={transition:?} policy={policy:?} observer_capabilities=0");

        // Always release and reap before any behavioral assertion, including RED.
        let released = release.send(());
        drop(release);
        // Body completion and live authority drain share the old five-second
        // completion budget. No additional deadline or polling is introduced.
        let deadline = Instant::now() + Duration::from_secs(5);
        let completed = completed.recv_timeout(deadline.saturating_duration_since(Instant::now()));
        let fence = if completed.is_ok() {
            authority_drain(&dirs)
        } else {
            Err(std::io::Error::other("worker body completion missing"))
        };
        let drained = match &fence {
            Ok(fence) => fence
                .ready
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .map_err(|error| format!("live-runtime drain incomplete: {error}"))
                .and_then(|result| result),
            Err(error) => Err(format!("live-runtime drain setup failed: {error}")),
        };
        let owner_live_at_drain = !owner.is_finished();
        let live_trace = std::fs::read_to_string(dirs.root.join("docker-requests.log"));
        println!("CUSTODY_LIVE_DRAIN case={case} detached_control={detached_control} completed={completed:?} drained={drained:?} executor_live={owner_live_at_drain} trace={live_trace:?}");

        // Cleanup is unconditional, even after a missing/failed/timed-out drain.
        // Queue fence release first. Runtime shutdown then drops any remaining
        // async lease owners, so a blocked fence actor can acquire/drop and join.
        let fence_release_sent = fence
            .as_ref()
            .map(|fence| fence.release.send(()).is_ok())
            .unwrap_or(false);
        let shutdown_sent = shutdown_tx.send(());
        drop(shutdown_tx);
        let reaped = owner.join();
        let fence_reaped = match fence {
            Ok(fence) => fence
                .actor
                .join()
                .map_err(|_| "authority-drain actor panicked".to_owned())
                .and_then(|result| result.map_err(|error| error.to_string())),
            Err(error) => Err(error.to_string()),
        };
        let resumed = resumed.try_recv();
        let reacquired = (|| -> anyhow::Result<()> {
            let transition = crate::server_transition::TransitionGuard::try_acquire(&dirs)?;
            let policy = PolicyOperationGuard::acquire(&dirs, 1)?;
            transition.validate(&dirs)?;
            policy.validate(&dirs, 1)?;
            Ok(())
        })();
        println!("CUSTODY_REAPED case={case} detached_control={detached_control} joined={} released={} completed={completed:?} drained={drained:?} fence_reaped={fence_reaped:?} shutdown_sent={} resumed={resumed:?} reacquired={reacquired:?}", reaped.is_ok(), released.is_ok(), shutdown_sent.is_ok());
        assert!(
            abort_received && at_worker.is_ok(),
            "fixture missed actual worker boundary; not custody RED"
        );
        assert!(
            matches!(caller_gone, Ok(true)),
            "caller cancellation was not awaited"
        );
        assert!(
            still_paused && owner_waiting,
            "worker had already escaped its pause; not custody RED"
        );
        assert!(
            released.is_ok() && matches!(resumed, Ok(true)),
            "pause timed out/disconnected; not custody RED"
        );
        assert!(completed.is_ok() && drained.is_ok() && owner_live_at_drain,
            "incomplete live-runtime authority drain; fixture failure, not custody RED: {drained:?}");
        assert!(
            fence_release_sent && fence_reaped.is_ok() && shutdown_sent.is_ok(),
            "authority-drain/runtime cleanup failed: {fence_reaped:?}"
        );
        assert!(
            matches!(reaped, Ok(Err(ref e)) if e.is_cancelled()),
            "cancelled root/runtime was not reaped"
        );
        assert!(reacquired.is_ok(), "worker exit leaked T/P: {reacquired:?}");
        assert_live_requests(&http, 1).await;
        let live_trace = live_trace.expect("could not capture Docker trace under the live fence");
        assert_eq!(
            std::fs::read_to_string(dirs.root.join("docker-requests.log")).unwrap(),
            live_trace,
            "lifecycle calls appeared after the live authority drain"
        );
        if detached_control {
            assert_eq!(
                live_trace.lines().collect::<Vec<_>>(),
                vec![
                    "GET /containers/fika-headless-1/json HTTP/1.1",
                    "GET /containers/fika-headless-1/json HTTP/1.1",
                    "POST /containers/fika-headless-1/start HTTP/1.1",
                ],
                "known-bad detached root's Start was suppressed by shutdown"
            );
            println!("DETACHED_CALLER_CONTROL case={case} live_fence_observed_start=1 worker_custody_evidence=false");
        } else {
            assert_no_lifecycle_mutation(&dirs, 1);
        }
        preserved.assert_unchanged();
        if commit {
            assert_eq!(
                std::fs::read(dirs.headless_upper(1).join(LARGE)).unwrap(),
                bytes,
                "detached mutation worker did not finish its real verified copy"
            );
            let receipt: Value =
                serde_json::from_slice(&std::fs::read(state(&dirs, "preparation.json")).unwrap())
                    .unwrap();
            assert!(receipt["files"][LARGE].is_object());
        } else {
            assert!(!dirs.headless_upper(1).join(LARGE).exists());
            assert!(!state(&dirs, "preparation.json").exists());
        }
        if detached_control {
            assert!(matches!(transition, Ok(LeaseState::Busy)) && matches!(policy, Ok(LeaseState::Busy)),
                "known-bad inner caller did not retain actual guards: T={transition:?} P={policy:?}");
        } else {
            assert!(
                matches!(transition, Ok(LeaseState::Busy)),
                "cancelled {case} worker released T while still paused: {transition:?}"
            );
            assert!(
                matches!(policy, Ok(LeaseState::Busy)),
                "cancelled {case} worker released P while still paused: {policy:?}"
            );
        }
    });
}

#[test]
fn owned_materializations_live_drain_exposes_detached_caller_start() {
    // Harness negative control, NOT production-worker custody: retaining an
    // inner root must reveal its unauthorized Start despite outer cancellation.
    observe_cancelled_worker(
        "headless::exclusions::materialization_tests::owned_materializations_live_drain_exposes_detached_caller_start",
        "diagnostic-publication-owned-detached-caller-control",
        true,
        true,
    );
}

#[test]
fn owned_materializations_cancelled_inventory_retains_authority() {
    // Break caught: cancellation drops both root leases while inventory still reads publication.
    cancelled_worker(
        "headless::exclusions::materialization_tests::owned_materializations_cancelled_inventory_retains_authority",
        "diagnostic-publication-owned-cancelled-inventory",
        false,
    );
}

#[test]
fn owned_materializations_cancelled_commit_retains_authority() {
    // Break caught: final mutation retains only P and can outlive source authority T.
    cancelled_worker(
        "headless::exclusions::materialization_tests::owned_materializations_cancelled_commit_retains_authority",
        "diagnostic-publication-owned-cancelled-commit",
        true,
    );
}

fn owned_source_race(name: &str, case: &str, confinement: bool) {
    test_support::run(name, case, |f| async move {
        use crate::headless::provisioning::preparation_probe;
        use sha2::Digest;
        use std::time::Duration;

        const EARLIER: &str = "BepInEx/plugins/A-Retire.dll";
        let (http, spt) = test_support::empty_manifest_client().await;
        let dirs = f.dirs.clone();
        let preserved = Preserved::seed(&dirs);
        write(&dirs.mod_overlay().join(EARLIER), ONE);
        write(&dirs.mod_overlay().join(REL), ONE);
        let transition = crate::server_transition::acquire(&dirs).await.unwrap();
        let policy_guard = lifecycle::acquire(&dirs, 1).unwrap();
        let guard =
            PreparationGuard::from_held(&dirs, 1, transition.clone(), policy_guard).unwrap();
        prepare(&f, &spt, &guard).await;
        assert_live_requests(&http, 1).await;
        // Intentional baseline RED here. Neither source actor nor pause may be
        // armed until BOTH destinations have genuine production creation proof.
        assert_owned(&dirs, ONE);
        assert_owned_path(&dirs, EARLIER, ONE);
        drop(guard);
        drop(transition);
        let old_journal = std::fs::read(state(&dirs, "journal.json")).unwrap();
        let old_receipt = std::fs::read(state(&dirs, "preparation.json")).unwrap();
        let old_files: Vec<_> = [EARLIER, REL]
            .into_iter()
            .map(|relative| {
                let path = dirs.headless_upper(1).join(relative);
                let metadata = std::fs::symlink_metadata(&path).unwrap();
                (
                    relative,
                    metadata.dev(),
                    metadata.ino(),
                    xattr(&path, TOKEN),
                )
            })
            .collect();
        let old_generations =
            [dirs.headless_upper(1), dirs.headless_overlay(1)].map(|path| xattr(&path, GENERATION));

        // Earlier lexical path becomes a retirement candidate, later path a
        // replacement. Initial ownership/receipt remain genuine and untouched.
        std::fs::remove_file(dirs.mod_overlay().join(EARLIER)).unwrap();
        let source = dirs.mod_overlay().join(REL);
        write(&source, TWO);
        let outside = dirs.root.join("uncooperative-source.dll");
        if confinement {
            write(&outside, TWO); // Same bytes: rejection must enforce confinement, not just hashing.
        }
        let retained = dirs.root.join("retained-current-publication.dll");
        let (entered, release, resumed) = preparation_probe::arm();
        let task = tokio::spawn(stopped_start_root(f, spt));
        let captured = entered.recv_timeout(Duration::from_secs(5));
        let expected_digest = format!("{:x}", sha2::Sha256::digest(TWO));
        let correct_capture = captured.as_ref().is_ok_and(|capture| {
            capture.files.len() == 1
                && !capture.files.contains_key(Path::new(EARLIER))
                && capture.files.get(Path::new(REL)) == Some(&(expected_digest.clone(), 12))
        });
        // Only an independent uncooperative actor changes source evidence. It
        // owns paths and a Boolean, never an application lease or inventory.
        let actor = correct_capture.then(|| {
            let source = source.clone();
            let outside = outside.clone();
            std::thread::Builder::new()
                .spawn(move || -> std::io::Result<()> {
                    if confinement {
                        std::fs::rename(&source, &retained)?;
                        std::os::unix::fs::symlink(&outside, &source)?;
                    } else {
                        std::fs::write(&source, b"revision-bad")?;
                    }
                    Ok(())
                })
                .and_then(|actor| {
                    actor
                        .join()
                        .map_err(|_| std::io::Error::other("source mutation actor panicked"))?
                })
        });
        let actor_succeeded = matches!(&actor, Some(Ok(())));
        println!("SOURCE_RACE_CAPTURE case={case} captured={captured:?} correct={correct_capture} actor_ran={actor_succeeded} actor={actor:?} expected_sha256={expected_digest} expected_size=12 earlier_absent=true");
        // Even missed capture, actor failure or worker refusal must release/reap.
        let released = release.send(());
        drop(release);
        let outcome = task.await;
        let resumed = resumed.try_recv();
        assert!(
            captured.is_ok() && correct_capture,
            "fixture missed post-inventory evidence boundary; not source-race RED"
        );
        assert!(
            actor_succeeded,
            "source mutation actor failed; not source-race RED"
        );
        assert!(
            released.is_ok() && matches!(resumed, Ok(true)),
            "source-race pause timed out; not source-race RED"
        );
        let outcome = outcome.expect("source-race lifecycle task panicked");
        assert_live_requests(&http, 2).await;
        assert!(
            outcome.is_err(),
            "mutated/confined source escaped verification and allowed Start"
        );
        assert_no_lifecycle_mutation(&dirs, 3);
        for (relative, dev, ino, token) in old_files {
            let path = dirs.headless_upper(1).join(relative);
            assert_eq!(
                std::fs::read(&path).expect("owned path retired before full source preflight"),
                ONE,
                "old private bytes changed before source refusal: {relative}"
            );
            let metadata = std::fs::symlink_metadata(&path).unwrap();
            assert_eq!(
                (metadata.dev(), metadata.ino()),
                (dev, ino),
                "old private identity changed: {relative}"
            );
            assert_eq!(
                xattr(&path, TOKEN),
                token,
                "old ownership token changed: {relative}"
            );
        }
        assert_eq!(
            std::fs::read(state(&dirs, "journal.json")).unwrap(),
            old_journal
        );
        assert_eq!(
            std::fs::read(state(&dirs, "preparation.json")).unwrap(),
            old_receipt
        );
        assert_eq!(
            [dirs.headless_upper(1), dirs.headless_overlay(1)].map(|path| xattr(&path, GENERATION)),
            old_generations
        );
        preserved.assert_unchanged();
        if confinement {
            assert_eq!(std::fs::read_link(&source).unwrap(), outside);
            assert_eq!(std::fs::read(source).unwrap(), TWO);
        } else {
            assert_eq!(std::fs::read(source).unwrap(), b"revision-bad");
        }
        println!("SOURCE_RACE_REFUSED case={case} mutation_reached=true old_owned_paths_preserved=2 starts=0 stops=0 inspects=3");
    });
}

#[test]
fn owned_materializations_source_mutation_refuses_before_retirement() {
    // Break caught: byte verification fails only after an earlier owned path was already retired.
    owned_source_race(
        "headless::exclusions::materialization_tests::owned_materializations_source_mutation_refuses_before_retirement",
        "diagnostic-publication-owned-source-mutation",
        false,
    );
}

#[test]
fn owned_materializations_source_mutation_refuses_before_retirement_confinement() {
    // Break caught: same-byte source alias escapes confinement or permits earlier retirement first.
    owned_source_race(
        "headless::exclusions::materialization_tests::owned_materializations_source_mutation_refuses_before_retirement_confinement",
        "diagnostic-publication-owned-source-confinement",
        true,
    );
}

#[test]
fn owned_materializations_publication_writers_respect_inventory_lease() {
    test_support::run(
        "headless::exclusions::materialization_tests::owned_materializations_publication_writers_respect_inventory_lease",
        "diagnostic-publication-owned-publisher-remove-lease",
        |f| async move {
            use crate::{
                cli::common::CliContext,
                db::Database,
                headless::provisioning::{inventory_probe, worker_probe},
            };
            use std::{sync::mpsc, time::{Duration, Instant}};

            // Logical SQLite reads only: never open/hash/copy the database inode.
            fn publication_rows(db: &Database) -> anyhow::Result<String> {
                let mods = db.list_mods()?;
                let files = mods.iter().map(|m| db.get_files_for_mod(m.id))
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                Ok(format!("{mods:?}\n{files:?}\n{:?}\n{:?}\n{:?}",
                    db.list_groups()?, db.list_pending_ops()?, db.list_pending_updates()?))
            }

            #[derive(Debug, PartialEq, Eq)]
            struct Entry {
                mode: u32,
                dev: u64,
                ino: u64,
                links: u64,
                bytes: Vec<u8>,
                hash: Option<String>,
            }

            fn namespace(dirs: &QumaDirs) -> std::io::Result<BTreeMap<PathBuf, Entry>> {
                fn visit(path: &Path, out: &mut BTreeMap<PathBuf, Entry>) -> std::io::Result<()> {
                    let m = match std::fs::symlink_metadata(path) {
                        Ok(m) => m,
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
                        Err(e) => return Err(e),
                    };
                    let bytes = if m.is_file() {
                        std::fs::read(path)?
                    } else if m.file_type().is_symlink() {
                        use std::os::unix::ffi::OsStrExt;
                        std::fs::read_link(path)?.as_os_str().as_bytes().to_vec()
                    } else {
                        Vec::new()
                    };
                    let hash = m.is_file().then(||
                        format!("{:032x}", xxhash_rust::xxh3::xxh3_128(&bytes)));
                    out.insert(path.to_owned(), Entry {
                        mode: m.mode(), dev: m.dev(), ino: m.ino(), links: m.nlink(), bytes, hash,
                    });
                    if m.is_dir() {
                        for child in std::fs::read_dir(path)? {
                            visit(&child?.path(), out)?;
                        }
                    }
                    Ok(())
                }
                let mut out = BTreeMap::new();
                // Deliberately enumerate payload/state roots, never dirs.root or db_path.
                for root in [
                    dirs.mod_overlay(), dirs.headless_base.clone(),
                    dirs.headless_overlay(1), dirs.headless_upper(2),
                    dirs.root.join("headless-policy/client-1"),
                    dirs.root.join("queue"), dirs.config_path(),
                    dirs.spt_server.join("shared-sentinel"),
                ] {
                    visit(&root, &mut out)?;
                }
                Ok(out)
            }

            let (http, spt) = test_support::empty_manifest_client().await;
            let dirs = f.dirs.clone();
            let preserved = Preserved::seed(&dirs);
            write(&dirs.mod_overlay().join(REL), ONE);
            const UNRELATED: &str = "BepInEx/plugins/LeaseUnrelated.dll";
            const UNRELATED_BYTES: &[u8] = b"unrelated publication\n";
            write(&dirs.mod_overlay().join(UNRELATED), UNRELATED_BYTES);
            let (installed_id, worker_rows) = {
                let db = f.db.lock();
                let id = db.insert_mod(Some(100), Some(200), "Publication lifecycle",
                    Some("publication-lifecycle"), "1", "forge", None, None).unwrap();
                let unrelated = db.insert_mod(Some(101), Some(201), "Unrelated publication",
                    Some("unrelated-publication"), "7", "forge", None, None).unwrap();
                for (mod_id, path, bytes) in [(id, REL, ONE), (unrelated, UNRELATED, UNRELATED_BYTES)] {
                    let hash = format!("{:032x}", xxhash_rust::xxh3::xxh3_128(bytes));
                    db.insert_file(mod_id, path, Some(&hash), Some(bytes.len() as i64)).unwrap();
                }
                db.save_groups_atomic(&[
                    ("Published".into(), "published".into(), "optional".into(), false, vec![id]),
                    ("Unrelated excluded".into(), "unrelated-excluded".into(), "optional".into(), true, vec![unrelated]),
                ]).unwrap();
                assert_eq!(db.get_mod(id).unwrap().unwrap().forge_mod_id, Some(100));
                // The actual root subsequently loads its PolicySnapshot from this connection.
                PolicySnapshot::load(&db).unwrap();
                (id, publication_rows(&db).unwrap())
            };
            let mut config = crate::config::Config::default();
            config.queue_changes = false;
            let ctx = CliContext {
                dirs: dirs.clone(),
                spt_info: crate::spt::detect::SptInfo {
                    root: dirs.spt_server.clone(),
                    spt_version: "4.0.13".into(),
                    tarkov_version: "0.16.9-40087".into(),
                },
                config,
                db: Database::open(&dirs.db_path()).unwrap(),
                forge: crate::forge::client::ForgeClient::with_base_url("http://127.0.0.1:1".into()).unwrap(),
                container_mgr: Some(f.manager.clone()),
            };
            assert_eq!(ctx.db.get_mod(installed_id).unwrap().unwrap().forge_mod_id, Some(100));
            assert_eq!(crate::cli::common::resolve_installed_mod("100", &ctx).unwrap().id, installed_id,
                "the actual CLI numeric lookup must resolve the seeded Forge100 locally");
            assert_eq!(publication_rows(&ctx.db).unwrap(), worker_rows,
                "worker and CLI must see the same real installed publication before cancellation");

            let (entered, release, resumed) = inventory_probe::arm_observed();
            let completed = worker_probe::arm(worker_probe::Phase::Inventory);
            let (abort_tx, abort_rx) = mpsc::channel();
            let (cancelled_tx, cancelled_rx) = mpsc::channel();
            let (shutdown_tx, shutdown_rx) = mpsc::channel();
            // No observer owns/clones authority. Keep the two-worker executor live
            // until an independent ordered T/P fence has captured the trace.
            let owner = std::thread::spawn(move || {
                let runtime = tokio::runtime::Builder::new_multi_thread()
                    .worker_threads(2).enable_all().build().unwrap();
                let root = runtime.spawn(stopped_start_root(f, spt));
                let _ = abort_tx.send(root.abort_handle());
                let outcome = runtime.block_on(root);
                let _ = cancelled_tx.send(matches!(&outcome, Err(e) if e.is_cancelled()));
                let _ = shutdown_rx.recv_timeout(Duration::from_secs(10));
                drop(runtime);
                outcome
            });
            let abort = abort_rx.recv_timeout(Duration::from_secs(5));
            let at_worker = entered.recv_timeout(Duration::from_secs(5));
            let abort_received = abort.is_ok();
            if let Ok(abort) = abort {
                abort.abort();
                drop(abort);
            }
            let caller_gone = cancelled_rx.recv_timeout(Duration::from_secs(5));
            let still_paused = matches!(resumed.try_recv(), Err(mpsc::TryRecvError::Empty));
            let owner_waiting = !owner.is_finished();
            let transition = probe_lease(&dirs.root.join(".quma-server-transition.lock"));
            let policy = probe_lease(&dirs.root.join("headless-policy/client-1.lock"));
            println!("PUBLISHER_PAUSED entered={at_worker:?} outer_caller_gone={caller_gone:?} still_paused={still_paused} owner_waiting={owner_waiting} transition={transition:?} policy={policy:?} observer_capabilities=0");

            // No synthetic T gate, no DB guard across the call, and no ownership4 check.
            let before_rows = publication_rows(&ctx.db);
            let before_namespace = namespace(&dirs);
            let removal = crate::cli::remove::run("100", false, true, false, &ctx).await;
            let after_rows = publication_rows(&ctx.db);
            let after_namespace = namespace(&dirs);
            let paused_after_call = matches!(resumed.try_recv(), Err(mpsc::TryRecvError::Empty));
            let transition_after = probe_lease(&dirs.root.join(".quma-server-transition.lock"));
            let policy_after = probe_lease(&dirs.root.join("headless-policy/client-1.lock"));
            println!("PUBLISHER_RESULT removal={removal:?} paused={paused_after_call} transition={transition_after:?} policy={policy_after:?}");

            // Unconditional release, live drain, and reaping precede ALL behavioral
            // assertions. Deletion by the old producer may make inventory fail;
            // body completion is still observed, not mistaken for capture drop.
            let released = release.send(());
            drop(release);
            let deadline = Instant::now() + Duration::from_secs(5);
            let fence = authority_drain(&dirs);
            let completed = completed.recv_timeout(deadline.saturating_duration_since(Instant::now()));
            let drained = match &fence {
                Ok(fence) => fence.ready.recv_timeout(deadline.saturating_duration_since(Instant::now()))
                    .map_err(|e| format!("live-runtime drain incomplete: {e}"))
                    .and_then(|result| result),
                Err(e) => Err(format!("live-runtime drain setup failed: {e}")),
            };
            let owner_live_at_drain = !owner.is_finished();
            let live_trace = if drained.is_ok() {
                std::fs::read_to_string(dirs.root.join("docker-requests.log"))
            } else {
                Err(std::io::Error::other("live-fence trace unavailable: authority drain failed"))
            };
            println!("PUBLISHER_LIVE_DRAIN completed={completed:?} drained={drained:?} executor_live={owner_live_at_drain} trace={live_trace:?}");
            let fence_release_sent = fence.as_ref()
                .map(|fence| fence.release.send(()).is_ok()).unwrap_or(false);
            let shutdown_sent = shutdown_tx.send(());
            drop(shutdown_tx);
            let reaped = owner.join();
            let fence_reaped = match fence {
                Ok(fence) => fence.actor.join()
                    .map_err(|_| "authority-drain actor panicked".to_owned())
                    .and_then(|result| result.map_err(|e| e.to_string())),
                Err(e) => Err(e.to_string()),
            };
            let resumed = resumed.try_recv();
            let reacquired = (|| -> anyhow::Result<()> {
                let transition = crate::server_transition::TransitionGuard::try_acquire(&dirs)?;
                let policy = PolicyOperationGuard::acquire(&dirs, 1)?;
                transition.validate(&dirs)?;
                policy.validate(&dirs, 1)?;
                Ok(())
            })();
            println!("PUBLISHER_REAPED joined={} released={} completed={completed:?} drained={drained:?} fence_reaped={fence_reaped:?} shutdown_sent={} resumed={resumed:?} reacquired={reacquired:?}", reaped.is_ok(), released.is_ok(), shutdown_sent.is_ok());

            assert!(abort_received && at_worker.is_ok(), "missed actual Inventory boundary; not producer RED");
            assert!(matches!(caller_gone, Ok(true)), "outer caller cancellation not acknowledged");
            assert!(still_paused && owner_waiting && paused_after_call, "worker escaped pause; not producer RED");
            assert!(matches!(transition, Ok(LeaseState::Busy)) && matches!(policy, Ok(LeaseState::Busy)),
                "actual cancelled worker did not retain T/P");
            assert!(matches!(transition_after, Ok(LeaseState::Busy)) && matches!(policy_after, Ok(LeaseState::Busy)),
                "worker authority was not held throughout actual removal");
            assert!(released.is_ok() && matches!(resumed, Ok(true)), "pause timeout/disconnection; not producer RED");
            assert!(completed.is_ok() && drained.is_ok() && owner_live_at_drain,
                "incomplete live-runtime authority drain; not producer RED: {drained:?}");
            assert!(fence_release_sent && fence_reaped.is_ok() && shutdown_sent.is_ok(),
                "authority-drain/runtime cleanup failed: {fence_reaped:?}");
            assert!(matches!(reaped, Ok(Err(ref e)) if e.is_cancelled()), "cancelled root/runtime not reaped");
            assert!(reacquired.is_ok(), "worker exit leaked T/P: {reacquired:?}");
            assert_live_requests(&http, 1).await;
            let live_trace = live_trace.expect("missing live-fence Docker trace");
            assert_eq!(std::fs::read_to_string(dirs.root.join("docker-requests.log")).unwrap(), live_trace,
                "lifecycle calls appeared after live authority drain");
            assert_no_lifecycle_mutation(&dirs, 1);
            preserved.assert_unchanged();
            let before_rows = before_rows.expect("pre-removal logical DB snapshot failed");
            let after_rows = after_rows.expect("post-removal logical DB snapshot failed");
            let before_namespace = before_namespace.expect("pre-removal namespace snapshot failed");
            let after_namespace = after_namespace.expect("post-removal namespace snapshot failed");
            assert_eq!(before_rows, worker_rows, "installed publication changed before producer call");
            assert!(removal.is_err(),
                "actual removal succeeded despite retained inventory T; rows_changed={} namespace_changed={}",
                before_rows != after_rows, before_namespace != after_namespace);
            let refusal = format!("{:#}", removal.unwrap_err());
            assert!(refusal.contains("server operation busy"),
                "expected real transition-busy refusal, not setup/not-found: {refusal}");
            assert_eq!(after_rows, before_rows, "busy producer mutated logical publication/policy/queue rows");
            assert_eq!(after_namespace, before_namespace, "busy producer mutated source/private namespace or bytes");
        },
    );
}

#[test]
fn owned_materializations_publication_preserves_running_private_client() {
    test_support::run(
        "headless::exclusions::materialization_tests::owned_materializations_publication_preserves_running_private_client",
        "diagnostic-publication-owned-publisher-private-running",
        |f| async move {
            use crate::{cli::common::CliContext, db::Database};
            use std::time::Duration;

            fn other_rows(db: &Database, target: i64) -> anyhow::Result<String> {
                let mods = db.list_mods()?.into_iter().filter(|m| m.id != target).collect::<Vec<_>>();
                let files = mods.iter().map(|m| db.get_files_for_mod(m.id))
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                Ok(format!("{mods:?}\n{files:?}\n{:?}\n{:?}\n{:?}",
                    db.list_groups()?, db.list_pending_ops()?, db.list_pending_updates()?))
            }

            #[derive(Debug, PartialEq, Eq)]
            struct Entry {
                mode: u32,
                dev: u64,
                ino: u64,
                links: u64,
                bytes: Vec<u8>,
                hash: Option<String>,
            }

            fn private_state(dirs: &QumaDirs, unrelated: &str) -> std::io::Result<BTreeMap<PathBuf, Entry>> {
                fn visit(path: &Path, out: &mut BTreeMap<PathBuf, Entry>) -> std::io::Result<()> {
                    let m = std::fs::symlink_metadata(path)?;
                    let bytes = if m.is_file() {
                        std::fs::read(path)?
                    } else if m.file_type().is_symlink() {
                        use std::os::unix::ffi::OsStrExt;
                        std::fs::read_link(path)?.as_os_str().as_bytes().to_vec()
                    } else {
                        Vec::new()
                    };
                    let hash = m.is_file().then(||
                        format!("{:032x}", xxhash_rust::xxh3::xxh3_128(&bytes)));
                    out.insert(path.to_owned(), Entry {
                        mode: m.mode(), dev: m.dev(), ino: m.ino(), links: m.nlink(), bytes, hash,
                    });
                    if m.is_dir() {
                        for child in std::fs::read_dir(path)? {
                            visit(&child?.path(), out)?;
                        }
                    }
                    Ok(())
                }
                let mut out = BTreeMap::new();
                // All roots are payload/state paths; never scan/open the live DB inode.
                for root in [
                    dirs.headless_base.clone(), dirs.headless_overlay(1),
                    dirs.headless_upper(2), dirs.root.join("headless-policy/client-1"),
                    dirs.root.join("queue"), dirs.config_path(),
                    dirs.spt_server.join("shared-sentinel"), dirs.mod_overlay().join(unrelated),
                ] {
                    visit(&root, &mut out)?;
                }
                Ok(out)
            }

            fn assert_running_native(inspect: &Value, dirs: &QumaDirs) {
                assert_eq!(inspect["Id"], "owned-id");
                assert_eq!(inspect["Name"], "/fika-headless-1");
                assert_eq!(inspect["State"]["Status"], "running");
                assert_eq!(inspect["State"]["Running"], true);
                assert_eq!(inspect["State"]["Paused"], false);
                assert_eq!(inspect["State"]["Restarting"], false);
                assert_eq!(inspect["Config"]["Labels"]["managed-by"], "quma");
                assert_eq!(inspect["Config"]["Labels"]["quma.managed-by"], "quartermaster-clients");
                assert_eq!(inspect["Config"]["Labels"]["quma.client.index"], "1");
                assert_eq!(inspect["Config"]["Env"], serde_json::json!(["PROFILE_ID=profile"]));
                assert_eq!(inspect["HostConfig"]["Binds"], serde_json::json!([
                    format!("{}:/opt/tarkov:O,upperdir={},workdir={}",
                        dirs.headless_base.display(), dirs.headless_upper(1).display(), dirs.headless_work(1).display()),
                    format!("{}:/.wine:rw,Z", dirs.headless_wine_prefix(1).display()),
                ]));
                assert_eq!(inspect["Mounts"], serde_json::json!([]));
            }

            let (http, spt) = test_support::empty_manifest_client().await;
            let dirs = f.dirs.clone();
            let preserved = Preserved::seed(&dirs);
            let source = dirs.mod_overlay().join(REL);
            let target = dirs.headless_upper(1).join(REL);
            assert!(matches!(std::fs::symlink_metadata(&target), Err(e) if e.kind() == std::io::ErrorKind::NotFound),
                "private payload must be absent before ordinary preparation");
            write(&source, ONE);
            const UNRELATED: &str = "BepInEx/plugins/RunningUnrelated.dll";
            const UNRELATED_BYTES: &[u8] = b"unrelated running publication\n";
            write(&dirs.mod_overlay().join(UNRELATED), UNRELATED_BYTES);
            let (installed_id, initial_other_rows, initial_target_files) = {
                let db = f.db.lock();
                let id = db.insert_mod(Some(100), Some(200), "Publication lifecycle",
                    Some("publication-lifecycle"), "1", "forge", None, None).unwrap();
                let unrelated = db.insert_mod(Some(101), Some(201), "Unrelated running publication",
                    Some("unrelated-running-publication"), "7", "forge", None, None).unwrap();
                for (mod_id, path, bytes) in [(id, REL, ONE), (unrelated, UNRELATED, UNRELATED_BYTES)] {
                    let hash = format!("{:032x}", xxhash_rust::xxh3::xxh3_128(bytes));
                    db.insert_file(mod_id, path, Some(&hash), Some(bytes.len() as i64)).unwrap();
                }
                db.save_groups_atomic(&[
                    ("Published".into(), "published".into(), "optional".into(), false, vec![id]),
                    ("Unrelated excluded".into(), "unrelated-excluded".into(), "optional".into(), true, vec![unrelated]),
                ]).unwrap();
                assert_eq!(db.get_mod(id).unwrap().unwrap().forge_mod_id, Some(100));
                PolicySnapshot::load(&db).unwrap();
                (id, other_rows(&db, id).unwrap(), format!("{:?}", db.get_files_for_mod(id).unwrap()))
            };
            let mut config = crate::config::Config::default();
            config.queue_changes = false;
            config.headless = Some(crate::config::HeadlessConfig {
                clients: vec![crate::config::HeadlessClientDef::default()],
                ..Default::default()
            });
            let ctx = CliContext {
                dirs: dirs.clone(),
                spt_info: crate::spt::detect::SptInfo {
                    root: dirs.spt_server.clone(), spt_version: "4.0.13".into(),
                    tarkov_version: "0.16.9-40087".into(),
                },
                config,
                db: Database::open(&dirs.db_path()).unwrap(),
                forge: crate::forge::client::ForgeClient::with_base_url("http://127.0.0.1:1".into()).unwrap(),
                container_mgr: Some(f.manager.clone()),
            };
            assert_eq!(crate::cli::common::resolve_installed_mod("100", &ctx).unwrap().id, installed_id);
            assert_eq!(other_rows(&ctx.db, installed_id).unwrap(), initial_other_rows);
            assert_eq!(format!("{:?}", ctx.db.get_files_for_mod(installed_id).unwrap()), initial_target_files);

            // Real preparation copies the initially absent payload and issues ordinary
            // Start. No proof factory, manual private copy, or simulated running toggle.
            let started = stopped_start_root(test_support::Fixture {
                dirs: dirs.clone(), manager: f.manager.clone(), db: f.db.clone(),
            }, spt).await;
            // Awaiting the root is not alone a capture-drop witness. Fence actual T/P
            // while this runtime is live, then release/join BEFORE invoking publication.
            let fence = authority_drain(&dirs);
            let drained = match &fence {
                Ok(fence) => fence.ready.recv_timeout(Duration::from_secs(5))
                    .map_err(|e| format!("pre-publication authority drain incomplete: {e}"))
                    .and_then(|result| result),
                Err(e) => Err(format!("pre-publication authority drain setup failed: {e}")),
            };
            let fence_released = fence.as_ref().map(|fence| fence.release.send(()).is_ok()).unwrap_or(false);
            let fence_reaped = match fence {
                Ok(fence) => fence.actor.join()
                    .map_err(|_| "pre-publication drain actor panicked".to_owned())
                    .and_then(|result| result.map_err(|e| e.to_string())),
                Err(e) => Err(e.to_string()),
            };
            assert!(drained.is_ok() && fence_released && fence_reaped.is_ok(),
                "pre-publication fence not released/reaped: {drained:?} {fence_reaped:?}");
            assert!(started.is_ok(), "actual ordinary preparation/Start failed: {started:?}");
            assert_eq!(probe_lease(&dirs.root.join(".quma-server-transition.lock")).unwrap(), LeaseState::Free);
            assert_eq!(probe_lease(&dirs.root.join("headless-policy/client-1.lock")).unwrap(), LeaseState::Free);
            preserved.assert_unchanged();
            assert_eq!(std::fs::read(&source).unwrap(), ONE);
            assert_eq!(std::fs::read(&target).unwrap(), ONE);
            let private_metadata = std::fs::symlink_metadata(&target).unwrap();
            let source_metadata = std::fs::symlink_metadata(&source).unwrap();
            assert!(private_metadata.is_file(), "ordinary preparation did not create a regular private copy");
            assert_eq!(private_metadata.nlink(), 1, "private copy aliases another file");
            assert_ne!((private_metadata.dev(), private_metadata.ino()),
                (source_metadata.dev(), source_metadata.ino()), "private payload aliases shared publication");
            let receipt_bytes = std::fs::read(state(&dirs, "preparation.json")).unwrap();
            let receipt: Value = serde_json::from_slice(&receipt_bytes).unwrap();
            assert_eq!(receipt["version"], 2);
            assert!(receipt["files"][REL].is_object(), "ordinary Start did not verify real private payload");
            let before_inspect = serde_json::to_value(f.manager.inspect("fika-headless-1").await.unwrap()).unwrap();
            assert_running_native(&before_inspect, &dirs);
            let before_private = private_state(&dirs, UNRELATED).unwrap();
            let before_rows = other_rows(&ctx.db, installed_id).unwrap();
            assert_eq!(before_rows, initial_other_rows);
            assert_eq!(crate::cli::common::resolve_installed_mod("100", &ctx).unwrap().id, installed_id);

            // No test-held T/P or producer gate, and no disabled/empty headless bypass.
            let removal = crate::cli::remove::run("100", false, true, false, &ctx).await;
            let after_inspect = f.manager.inspect("fika-headless-1").await;
            let after_private = private_state(&dirs, UNRELATED);
            let after_rows = other_rows(&ctx.db, installed_id);
            let removed_row = ctx.db.get_mod(installed_id);
            let removed_files = ctx.db.get_files_for_mod(installed_id);
            assert_live_requests(&http, 1).await;
            let trace = std::fs::read_to_string(dirs.root.join("docker-requests.log")).unwrap();
            assert_eq!(trace.lines().collect::<Vec<_>>(), vec![
                "GET /containers/fika-headless-1/json HTTP/1.1",
                "GET /containers/fika-headless-1/json HTTP/1.1",
                "POST /containers/fika-headless-1/start HTTP/1.1",
                "GET /containers/fika-headless-1/json HTTP/1.1",
                "GET /containers/fika-headless-1/json HTTP/1.1",
            ], "running private client was stopped/restarted/recreated or extra probes issued");
            assert!(removal.is_ok(), "publication removal blocked by an independent running private copy: {removal:?}");
            assert!(matches!(std::fs::symlink_metadata(&source), Err(e) if e.kind() == std::io::ErrorKind::NotFound),
                "successful removal retained a published namespace entry");
            assert!(removed_row.unwrap().is_none(), "target installed row survived removal");
            assert!(removed_files.unwrap().is_empty(), "target file rows survived removal");
            let after_inspect = serde_json::to_value(after_inspect.unwrap()).unwrap();
            assert_running_native(&after_inspect, &dirs);
            assert_eq!(after_inspect, before_inspect, "original running identity/native bindings changed");
            assert_eq!(after_private.unwrap(), before_private,
                "source removal hot-retired or modified private payload/receipt/backings/operator state");
            assert_eq!(after_rows.unwrap(), before_rows, "unrelated publication/policy/queue rows changed");
            assert_eq!(std::fs::read(&target).unwrap(), ONE);
            assert_eq!(std::fs::read(state(&dirs, "preparation.json")).unwrap(), receipt_bytes);
            preserved.assert_unchanged();
        },
    );
}
