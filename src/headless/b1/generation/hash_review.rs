use super::{find_reusable, manifest_path, payload_key_for, receipt, receipt_path, reopen};
use crate::{
    dirs::QumaDirs,
    headless::b1::{tree, write_json, Entry, Generation},
    server_transition::TransitionGuard,
};
use sha2::{Digest as _, Sha256};
use std::{cell::RefCell, fs, io, os::unix::fs::PermissionsExt, path::Path, time::Instant};

#[derive(Clone, Copy, Debug, Default)]
struct HashWork {
    bytes: u64,
    files: usize,
}

thread_local! {
    static HASH_WORK: RefCell<Option<HashWork>> = const { RefCell::new(None) };
}

// Test-only equivalent of b1::sha256: retain its guarded open and count copied bytes,
// not file lengths or calls. The thread-local capture excludes other parallel tests.
pub(super) fn sha256(path: &Path) -> anyhow::Result<String> {
    let mut hasher = Sha256::new();
    let bytes = io::copy(&mut super::super::payload(path)?, &mut hasher)?;
    HASH_WORK.with(|capture| {
        if let Some(work) = capture.borrow_mut().as_mut() {
            work.bytes += bytes;
            work.files += 1;
        }
    });
    Ok(format!("{:x}", hasher.finalize()))
}

fn synthetic_generation(id: u32, lineage: &str, fill: u8) -> Generation {
    let files = [("a.dll", 65_536), ("b.dll", 262_144)]
        .into_iter()
        .map(|(name, size)| Entry {
            path: format!("BepInEx/plugins/{name}").into(),
            role: "plugin".into(),
            sha256: format!("{:x}", Sha256::digest(vec![fill; size])),
            size: size as u64,
            source: format!("BepInEx/plugins/{name}").into(),
            layer: 2,
        })
        .collect();
    let mut generation = Generation {
        id: format!("{id:032x}"),
        key: String::new(),
        lineage: lineage.into(),
        revision: 1,
        certificate: "synthetic-certificate".into(),
        layout: "SPT_Runtime".into(),
        eft_version: "synthetic-eft".into(),
        launch_eligible: true,
        files,
        defaults: vec![],
    };
    generation.key = payload_key_for(&generation);
    generation
}

fn persist(dirs: &QumaDirs, generation: &Generation, fill: u8) {
    for entry in &generation.files {
        let path = tree(dirs, &generation.id).join(&entry.path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, vec![fill; entry.size as usize]).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o444)).unwrap();
    }
    let document = receipt(generation);
    write_json(&manifest_path(dirs, &generation.id), &document).unwrap();
    write_json(&receipt_path(dirs, &generation.id), &document).unwrap();
    assert_eq!(reopen(dirs, &generation.id).unwrap(), *generation);
}

fn measure(dirs: &QumaDirs, candidate: &Generation, label: &str) -> (Option<Generation>, HashWork) {
    let acquiring = Instant::now();
    let guard = TransitionGuard::try_acquire(dirs).unwrap();
    let acquire_elapsed = acquiring.elapsed();
    let holding = Instant::now();
    guard.validate(dirs).unwrap();
    let contending = Instant::now();
    let error = TransitionGuard::try_acquire(dirs).unwrap_err();
    let contender_elapsed = contending.elapsed();
    assert!(error.to_string().contains("server operation busy"));

    HASH_WORK.with(|capture| {
        assert!(capture.replace(Some(HashWork::default())).is_none());
    });
    let searching = Instant::now();
    let selected = find_reusable(dirs, candidate);
    let lookup_elapsed = searching.elapsed();
    let work = HASH_WORK.with(|capture| capture.replace(None).unwrap());
    guard.validate(dirs).unwrap();
    let held_elapsed = holding.elapsed();
    drop(guard);
    assert!(TransitionGuard::try_acquire(dirs).is_ok());
    eprintln!(
        "b1_review_hash {label}: bytes={} files={} acquire_ns={} lookup_ns={} held_ns={} contender_ns={}",
        work.bytes,
        work.files,
        acquire_elapsed.as_nanos(),
        lookup_elapsed.as_nanos(),
        held_elapsed.as_nanos(),
        contender_elapsed.as_nanos(),
    );
    (selected.unwrap(), work)
}

#[test]
fn b1_review_hash_unrelated_candidates_do_not_hash_payload_under_transition_lock() {
    let mut measurements = Vec::new();
    // No match means every directory is considered, independently of read_dir order.
    for count in [0, 1, 4] {
        let temp = tempfile::tempdir().unwrap();
        let dirs = QumaDirs::from_root(temp.path().to_path_buf());
        let candidate = synthetic_generation(100, "wanted", b'w');
        for index in 0..count {
            let (lineage, fill) = if index % 2 == 0 {
                ("unrelated-lineage", b'w')
            } else {
                ("wanted", b'u')
            };
            let unrelated = synthetic_generation(index + 1, lineage, fill);
            persist(&dirs, &unrelated, fill);
        }
        for sample in 0..3 {
            let (selected, work) = measure(
                &dirs,
                &candidate,
                &format!("unrelated={count} sample={sample}"),
            );
            assert!(selected.is_none());
            measurements.push((count, sample, work));
        }
    }
    // Finish all samples before RED so --nocapture retains the complete cost curve.
    for (count, sample, work) in measurements {
        assert_eq!(
            work.bytes, 0,
            "unrelated={count} sample={sample}: unrelated payload was hashed under T"
        );
        assert_eq!(work.files, 0);
    }
}

#[test]
fn b1_review_hash_matching_candidate_is_fully_hashed_under_transition_lock() {
    let temp = tempfile::tempdir().unwrap();
    let dirs = QumaDirs::from_root(temp.path().to_path_buf());
    let existing = synthetic_generation(1, "wanted", b'w');
    persist(&dirs, &existing, b'w');
    let mut candidate = existing.clone();
    candidate.id = format!("{:032x}", 100);
    candidate.revision += 1;
    candidate.certificate = "new-certification".into();
    candidate.files[0].source = "different/source.dll".into();
    candidate.files[0].layer = 0;
    for sample in 0..3 {
        let (selected, work) = measure(&dirs, &candidate, &format!("matching sample={sample}"));
        assert_eq!(selected.unwrap().id, existing.id);
        assert_eq!(work.bytes, 327_680);
        assert_eq!(work.files, 2);
    }
}

#[test]
fn b1_review_hash_same_size_corrupt_matching_content_is_not_reused() {
    let temp = tempfile::tempdir().unwrap();
    let dirs = QumaDirs::from_root(temp.path().to_path_buf());
    let candidate = synthetic_generation(1, "wanted", b'w');
    persist(&dirs, &candidate, b'w');
    // Corrupt the second member without changing its size, mode, receipt, or manifest.
    let member = tree(&dirs, &candidate.id).join(&candidate.files[1].path);
    fs::set_permissions(&member, fs::Permissions::from_mode(0o644)).unwrap();
    fs::write(&member, vec![b'x'; 262_144]).unwrap();
    fs::set_permissions(&member, fs::Permissions::from_mode(0o444)).unwrap();
    assert_eq!(fs::metadata(&member).unwrap().len(), 262_144);
    assert!(reopen(&dirs, &candidate.id)
        .unwrap_err()
        .to_string()
        .contains("generation member digest drift"));
    for sample in 0..3 {
        let (selected, work) = measure(&dirs, &candidate, &format!("corrupt sample={sample}"));
        assert!(
            selected.is_none(),
            "matching metadata must not admit corrupt bytes"
        );
        assert_eq!(work.bytes, 327_680);
        assert_eq!(work.files, 2);
    }
}

#[test]
fn b1_review_hash_matching_candidate_still_requires_manifest_and_membership() {
    for changed in ["manifest", "membership"] {
        let temp = tempfile::tempdir().unwrap();
        let dirs = QumaDirs::from_root(temp.path().to_path_buf());
        let candidate = synthetic_generation(1, "wanted", b'w');
        persist(&dirs, &candidate, b'w');
        if changed == "manifest" {
            let mut document = receipt(&candidate);
            document.certificate = "not-the-receipt".into();
            write_json(&manifest_path(&dirs, &candidate.id), &document).unwrap();
        } else {
            fs::write(tree(&dirs, &candidate.id).join("unlisted.dll"), b"extra").unwrap();
        }
        let (selected, work) = measure(&dirs, &candidate, changed);
        assert!(
            selected.is_none(),
            "matching receipt must not bypass {changed} validation"
        );
        let expected_bytes = if changed == "manifest" { 0 } else { 327_680 };
        let expected_files = if changed == "manifest" { 0 } else { 2 };
        assert_eq!(work.bytes, expected_bytes);
        assert_eq!(work.files, expected_files);
    }
}
