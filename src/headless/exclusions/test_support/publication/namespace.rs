//! Owned namespace/layout counterfactuals for the ordinary preparation consumer.
use super::protected_snapshot;
use crate::dirs::QumaDirs;
use std::{
    collections::BTreeMap,
    os::unix::ffi::OsStrExt,
    os::unix::fs::{FileTypeExt, MetadataExt},
    path::{Path, PathBuf},
};

#[derive(Debug, PartialEq, Eq)]
struct SpecialEntry {
    mode: u32,
    rdev: u64,
    bytes: Vec<u8>,
    root_identity: Option<(u64, u64)>,
}

// lstat every entry. Only regular files are read; links retain their exact raw
// OsStr target, and owned targets outside the tree are included explicitly.
fn special_snapshot(
    dirs: &QumaDirs,
    owned_targets: &[&Path],
) -> (
    (BTreeMap<PathBuf, (u32, Vec<u8>)>, Vec<(u64, u64)>),
    BTreeMap<PathBuf, SpecialEntry>,
) {
    fn visit(path: &Path, out: &mut BTreeMap<PathBuf, SpecialEntry>, root_identity: bool) {
        let meta = std::fs::symlink_metadata(path).unwrap();
        if root_identity {
            assert!(
                meta.is_dir(),
                "protected publication root is not a directory"
            );
        }
        let bytes = if meta.file_type().is_symlink() {
            std::fs::read_link(path)
                .unwrap()
                .as_os_str()
                .as_bytes()
                .to_vec()
        } else if meta.is_file() {
            std::fs::read(path).unwrap()
        } else {
            Vec::new()
        };
        out.insert(
            path.to_owned(),
            SpecialEntry {
                mode: meta.mode(),
                rdev: meta.rdev(),
                bytes,
                root_identity: root_identity.then_some((meta.dev(), meta.ino())),
            },
        );
        if meta.is_dir() {
            for entry in std::fs::read_dir(path).unwrap() {
                visit(&entry.unwrap().path(), out, false);
            }
        }
    }
    let mut special = BTreeMap::new();
    for root in [
        dirs.headless_upper(1),
        dirs.headless_overlay(1).join("wine-prefix"),
        dirs.root.join("headless-policy/client-1"),
        dirs.root.join("queue"),
        dirs.root.join("unrelated"),
        dirs.spt_server.clone(),
        dirs.mod_overlay(),
        dirs.runtime_upper(),
        dirs.config_path(),
    ] {
        let root_identity =
            root == dirs.spt_server || root == dirs.mod_overlay() || root == dirs.runtime_upper();
        visit(&root, &mut special, root_identity);
    }
    for target in owned_targets {
        visit(target, &mut special, true);
    }
    (protected_snapshot(dirs), special)
}

// Counterfactual: a preservation oracle that records only a link's mode and
// path misses raw retargeting and writes through the link to an owned sibling.
#[test]
fn namespace_special_file_snapshot_sensitivity() {
    use std::os::unix::fs::symlink;
    let fixture = tempfile::tempdir().unwrap();
    let sibling = tempfile::tempdir_in(fixture.path().parent().unwrap()).unwrap();
    let dirs = QumaDirs::from_root(fixture.path().to_owned());
    for path in [
        dirs.headless_base.clone(),
        dirs.headless_upper(1),
        dirs.headless_work(1),
        dirs.headless_overlay(1).join("wine-prefix"),
        dirs.root.join("headless-policy/client-1"),
        dirs.root.join("queue"),
        dirs.root.join("unrelated"),
        dirs.spt_server.clone(),
        dirs.mod_overlay(),
        dirs.runtime_upper(),
    ] {
        std::fs::create_dir_all(path).unwrap();
    }
    std::fs::write(
        dirs.spt_server.join("shared-publication.txt"),
        b"shared sentinel\n",
    )
    .unwrap();
    std::fs::write(dirs.config_path(), b"config sentinel").unwrap();
    let first = sibling.path().join("first");
    let second = sibling.path().join("second");
    std::fs::write(&first, b"first owned sentinel").unwrap();
    std::fs::write(&second, b"second owned sentinel").unwrap();
    let link = dirs.runtime_upper().join("owned-link");
    symlink(&first, &link).unwrap();
    let before = special_snapshot(&dirs, &[sibling.path()]);
    std::fs::remove_file(&link).unwrap();
    symlink(&second, &link).unwrap();
    let retargeted = special_snapshot(&dirs, &[sibling.path()]);
    assert_ne!(before, retargeted, "raw link retargeting escaped snapshot");
    std::fs::write(&second, b"mutated owned sentinel").unwrap();
    assert_ne!(
        retargeted,
        special_snapshot(&dirs, &[sibling.path()]),
        "owned target bytes escaped snapshot"
    );
    sibling.close().unwrap();
    fixture.close().unwrap();
}

// Counterfactual: replacing a publication root with byte-for-byte identical
// contents must not make a preserved root generation appear unchanged.
#[test]
fn namespace_root_identity_snapshot_sensitivity() {
    use std::os::unix::fs::symlink;

    fn copy_shape(source: &Path, destination: &Path) {
        let meta = std::fs::symlink_metadata(source).unwrap();
        std::fs::create_dir(destination).unwrap();
        for entry in std::fs::read_dir(source).unwrap() {
            let source = entry.unwrap().path();
            let destination = destination.join(source.file_name().unwrap());
            let entry_meta = std::fs::symlink_metadata(&source).unwrap();
            if entry_meta.is_dir() {
                copy_shape(&source, &destination);
            } else if entry_meta.file_type().is_symlink() {
                symlink(std::fs::read_link(&source).unwrap(), &destination).unwrap();
            } else {
                assert!(entry_meta.is_file());
                std::fs::copy(&source, &destination).unwrap();
                std::fs::set_permissions(&destination, entry_meta.permissions()).unwrap();
            }
        }
        std::fs::set_permissions(destination, meta.permissions()).unwrap();
    }

    for role in [
        "publication-base",
        "publication-mod-overlay",
        "publication-runtime-upper",
        "retained-source-root",
        "replacement-source-root",
    ] {
        let fixture = tempfile::tempdir().unwrap();
        let sibling = tempfile::tempdir_in(fixture.path().parent().unwrap()).unwrap();
        let dirs = QumaDirs::from_root(fixture.path().to_owned());
        for root in [
            dirs.headless_base.clone(),
            dirs.headless_upper(1),
            dirs.headless_work(1),
            dirs.headless_overlay(1).join("wine-prefix"),
            dirs.root.join("headless-policy/client-1"),
            dirs.root.join("queue"),
            dirs.root.join("unrelated"),
            dirs.spt_server.clone(),
            dirs.mod_overlay(),
            dirs.runtime_upper(),
        ] {
            std::fs::create_dir_all(root).unwrap();
        }
        std::fs::write(
            dirs.spt_server.join("shared-publication.txt"),
            b"shared sentinel\n",
        )
        .unwrap();
        std::fs::write(dirs.config_path(), b"config sentinel").unwrap();
        let observed_root = match role {
            "publication-base" => dirs.spt_server.clone(),
            "publication-mod-overlay" => dirs.mod_overlay(),
            "publication-runtime-upper" => dirs.runtime_upper(),
            "retained-source-root" | "replacement-source-root" => {
                let root = sibling.path().join(format!("observed-{role}"));
                std::fs::create_dir(&root).unwrap();
                root
            }
            _ => unreachable!(),
        };
        std::fs::write(observed_root.join("sentinel"), b"owned root bytes").unwrap();
        if role.ends_with("source-root") {
            symlink("sentinel", observed_root.join("raw-link")).unwrap();
        }
        let observed_owned = if role.ends_with("source-root") {
            vec![observed_root.as_path()]
        } else {
            Vec::new()
        };
        let before = special_snapshot(&dirs, &observed_owned);
        let old_meta = std::fs::symlink_metadata(&observed_root).unwrap();
        let retained = sibling.path().join(format!("unobserved-original-{role}"));
        std::fs::rename(&observed_root, &retained).unwrap();
        copy_shape(&retained, &observed_root);
        let new_meta = std::fs::symlink_metadata(&observed_root).unwrap();
        let old_id = (old_meta.dev(), old_meta.ino());
        let new_id = (new_meta.dev(), new_meta.ino());
        assert_ne!(
            old_id, new_id,
            "synthetic root did not change identity: {role}"
        );
        assert_eq!(
            std::fs::read(retained.join("sentinel")).unwrap(),
            b"owned root bytes"
        );
        assert_eq!(
            std::fs::read(observed_root.join("sentinel")).unwrap(),
            b"owned root bytes"
        );
        let after = special_snapshot(&dirs, &observed_owned);
        assert_eq!(
            before.0, after.0,
            "protected non-identity state changed: {role}"
        );
        fn nonidentity(
            entries: &BTreeMap<PathBuf, SpecialEntry>,
        ) -> BTreeMap<PathBuf, (u32, u64, Vec<u8>)> {
            entries
                .iter()
                .map(|(path, entry)| (path.clone(), (entry.mode, entry.rdev, entry.bytes.clone())))
                .collect()
        }
        assert_eq!(
            nonidentity(&before.1),
            nonidentity(&after.1),
            "non-identity tree changed: {role}"
        );
        println!("N1_ROOT_SETUP role={role} old_dev={} old_ino={} new_dev={} new_ino={} same_nonidentity=true retained_original_verified=true", old_id.0, old_id.1, new_id.0, new_id.1);
        assert_ne!(
            before, after,
            "root identity replacement escaped snapshot role={role}"
        );
        sibling.close().unwrap();
        fixture.close().unwrap();
        println!("N1_ROOT_IDENTITY_COMPLETE role={role} detected=true same_nonidentity=true different_identity=true retained_original_verified=true");
    }
}

use super::{seed, trace, OwnedManifest, OUTPUT, PRESERVED};
use crate::headless::exclusions::{lifecycle, PolicyOperationGuard, PolicySnapshot};
use futures_util::FutureExt;
use sha2::Digest;
use std::{
    collections::BTreeSet,
    io::{Seek, SeekFrom, Write},
    sync::atomic::Ordering,
};

const CURRENT_BODY: &str = "[{\"Crc\":3548996088,\"FileName\":\"layer.bundle\",\"ModPath\":\"user/mods/LayerProbe\",\"Size\":15}]";
const LEGACY_BODY: &str = CURRENT_BODY;
const WRONG_ROOT_BODY: &str = "[{\"Crc\":3548996088,\"FileName\":\"layer.bundle\",\"ModPath\":\"user/cache/LayerProbe\",\"Size\":15}]";
const CURRENT_ID: &str = "75fa10f9179569063629f4ce29020bf1b39e34ac204b97f77762c77ec7278a69";
const LEGACY_ID: &str = "f7b071727dc72884e947c88da6c20340b3b4e17bf0f60e27bd76fd47bf856b94";
const MUTATION_INITIAL: &str = "7c30a2f67ab6b95ac06d18c13eb5a15840d7234df4a727e3726c21be32381953";
const MUTATION_CHANGED: &str = "7d0654d1acffdb3c81870d8b08ccd73ce04a618809382a9c8617d218399e90c2";

#[derive(Clone, Copy)]
struct Case {
    id: &'static str,
    kind: &'static str,
    context: &'static str,
    phase: &'static str,
}

// Counterfactuals, in census order: losing inner-layout independence; accepting
// ambiguous markers or cross-layout manifest; following publication aliases,
// special leaves or destination directory aliases; filtering before validating
// excluded sources; trusting a replaced bound root; or publishing mixed bytes.
const CASES: [Case; 16] = [
    Case {
        id: "current-runtime-control",
        kind: "positive",
        context: "",
        phase: "control",
    },
    Case {
        id: "legacy-runtime-control",
        kind: "positive",
        context: "",
        phase: "control",
    },
    Case {
        id: "ambiguous-runtime-markers",
        kind: "refusal",
        context: "ambiguous SPT installation",
        phase: "layout",
    },
    Case {
        id: "legacy-baseline-wrong-root-manifest",
        kind: "refusal",
        context: "unsafe or inconsistent SPT bundle path",
        phase: "inventory_semantics",
    },
    Case {
        id: "plugin-contained-symlink",
        kind: "refusal",
        context: "unsupported published entry",
        phase: "namespace",
    },
    Case {
        id: "plugin-escaping-symlink",
        kind: "refusal",
        context: "unsupported published entry",
        phase: "namespace",
    },
    Case {
        id: "plugin-fifo",
        kind: "refusal",
        context: "unsupported published entry",
        phase: "namespace",
    },
    Case {
        id: "patcher-contained-symlink",
        kind: "refusal",
        context: "unsupported published entry",
        phase: "namespace",
    },
    Case {
        id: "config-default-contained-symlink",
        kind: "refusal",
        context: "unsupported published entry",
        phase: "namespace",
    },
    Case {
        id: "bundle-contained-alias",
        kind: "refusal",
        context: "opened file is outside the allowed namespace",
        phase: "namespace",
    },
    Case {
        id: "bundle-escaping-alias",
        kind: "refusal",
        context: "filesystem path escapes permitted root",
        phase: "namespace",
    },
    Case {
        id: "private-plugin-directory-alias",
        kind: "refusal",
        context: "directory aliases are unsupported for this filesystem view",
        phase: "destination",
    },
    Case {
        id: "excluded-plugin-contained-alias",
        kind: "refusal",
        context: "unsupported published entry",
        phase: "namespace",
    },
    Case {
        id: "excluded-plugin-fifo",
        kind: "refusal",
        context: "unsupported published entry",
        phase: "namespace",
    },
    Case {
        id: "held-source-root-replaced-before-read",
        kind: "refusal",
        context: "filesystem scope directory was replaced",
        phase: "namespace",
    },
    Case {
        id: "published-bytes-mutate-during-verified-copy",
        kind: "refusal",
        context: "published source mutated or failed verification",
        phase: "copy_verification",
    },
];

fn case(id: &str) -> Case {
    *CASES
        .iter()
        .find(|spec| spec.id == id)
        .expect("undeclared namespace case")
}

fn legacy(id: &str) -> bool {
    id.starts_with("legacy-")
}

fn excluded(id: &str) -> bool {
    id.starts_with("excluded-")
}

pub(crate) fn run_namespace_matrix(test_name: &'static str) {
    if std::env::var_os("QUMA_TASK2_ROOT").is_some() {
        let selected = std::env::var("QUMA_TASK2_CASE").expect("namespace child ID");
        let id = selected
            .strip_prefix("diagnostic-publication-namespace-")
            .expect("namespace prefix");
        let spec = case(id);
        super::super::run(
            test_name,
            &selected,
            |f| async move { run_case(f, spec).await },
        );
        return;
    }
    assert_eq!(
        format!("{:x}", sha2::Sha256::digest(CURRENT_BODY.as_bytes())),
        "75816a429916f4ee70733a95b3d1e5d037d85ec46e07556795d8a598fc172d23"
    );
    assert_eq!(
        format!("{:x}", sha2::Sha256::digest(LEGACY_BODY.as_bytes())),
        "75816a429916f4ee70733a95b3d1e5d037d85ec46e07556795d8a598fc172d23"
    );
    let mut completed = BTreeSet::new();
    for spec in CASES {
        super::super::run(
            test_name,
            &format!("diagnostic-publication-namespace-{}", spec.id),
            |f| async move { run_case(f, spec).await },
        );
        assert!(completed.insert(spec.id), "duplicate namespace case");
        println!(
            "NAMESPACE_CASE_COMPLETE id={} kind={} phase={} child_reaped=true fixture_removed=true",
            spec.id, spec.kind, spec.phase
        );
    }
    assert_eq!(completed.len(), 16);
    assert_eq!(completed, CASES.iter().map(|spec| spec.id).collect());
    assert_eq!(CASES.iter().filter(|s| s.kind == "positive").count(), 2);
    assert_eq!(CASES.iter().filter(|s| s.kind == "refusal").count(), 14);
}

pub(crate) fn assert_trace(id: &str, lines: &[String]) {
    let spec = case(id);
    assert!(
        lines.iter().all(|s| [
            "GET /containers/fika-headless-1/json HTTP/1.1",
            "POST /containers/fika-headless-1/start HTTP/1.1",
            "POST /containers/fika-headless-1/stop?t=1 HTTP/1.1",
        ]
        .contains(&s.as_str())),
        "unexpected namespace Docker request: {lines:?}"
    );
    assert_eq!(
        lines.iter().filter(|s| s.contains("/start")).count(),
        if spec.kind == "positive" { 2 } else { 1 },
        "case={id} trace={lines:?}"
    );
    assert_eq!(
        lines.iter().filter(|s| s.contains("/stop")).count(),
        1,
        "case={id} trace={lines:?}"
    );
}

pub(crate) fn assert_request_time(d: &QumaDirs, scenario: &str) {
    let id = scenario
        .strip_prefix("diagnostic-publication-namespace-")
        .unwrap();
    let inner = if legacy(id) { "SPT" } else { "SPT_Runtime" };
    assert!(
        !d.is_legacy(),
        "inner layout must retain managed outer layout"
    );
    let upper = d.headless_upper(1);
    let receipt: serde_json::Value = serde_json::from_slice(
        &std::fs::read(d.root.join("headless-policy/client-1/preparation.json")).unwrap(),
    )
    .unwrap();
    let m = std::fs::metadata(&upper).unwrap();
    assert_eq!(receipt["version"], 2);
    assert_eq!(receipt["upper_dev"], m.dev());
    assert_eq!(receipt["upper_ino"], m.ino());
    assert_eq!(
        receipt["inventory"],
        if legacy(id) { LEGACY_ID } else { CURRENT_ID }
    );
    let entries = receipt["files"].as_object().unwrap();
    assert_eq!(entries.len(), if excluded(id) { 6 } else { 7 });
    let expected: BTreeSet<String> = OUTPUT
        .iter()
        .filter(|(p, _, _)| !excluded(id) || *p != "BepInEx/plugins/BaseOnly.dll")
        .map(|(p, _, _)| p.replace("SPT_Runtime/", &format!("{inner}/")))
        .collect();
    assert_eq!(entries.keys().cloned().collect::<BTreeSet<_>>(), expected);
    for (path, bytes, digest) in OUTPUT {
        let name = path.replace("SPT_Runtime/", &format!("{inner}/"));
        if excluded(id) && path == "BepInEx/plugins/BaseOnly.dll" {
            assert!(!upper.join(&name).exists());
            continue;
        }
        assert_eq!(
            std::fs::read(upper.join(&name)).unwrap(),
            bytes.as_bytes(),
            "payload {name}"
        );
        assert_eq!(entries[&name]["digest"], digest);
        assert_eq!(entries[&name]["size"], bytes.len());
    }
    for (path, bytes) in PRESERVED {
        assert_eq!(
            std::fs::read(super::preserved_path(d, path)).unwrap(),
            bytes
        );
    }
    assert_eq!(
        std::fs::read(d.root.join("queue/queued.txt")).unwrap(),
        b"queued sentinel\n"
    );
    let journal: serde_json::Value = serde_json::from_slice(
        &std::fs::read(d.root.join("headless-policy/client-1/journal.json")).unwrap(),
    )
    .unwrap();
    assert!(matches!(journal["version"].as_u64(), Some(3 | 4)));
    let mut found = BTreeSet::new();
    fn collect(root: &Path, dir: &Path, found: &mut BTreeSet<String>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            let meta = std::fs::symlink_metadata(&path).unwrap();
            assert!(!meta.file_type().is_symlink(), "private payload alias");
            if meta.is_dir() {
                collect(root, &path, found);
            } else {
                assert!(meta.is_file(), "private payload special file");
                found.insert(
                    path.strip_prefix(root)
                        .unwrap()
                        .to_str()
                        .unwrap()
                        .to_owned(),
                );
            }
        }
    }
    for root in ["BepInEx/plugins", "BepInEx/patchers", "BepInEx/config"] {
        collect(&upper, &upper.join(root), &mut found);
    }
    collect(
        &upper,
        &upper.join(format!("{inner}/user/cache/bundles")),
        &mut found,
    );
    for (path, _) in PRESERVED.iter().take(2) {
        found.remove(*path);
    }
    assert_eq!(
        found, expected,
        "extra or missing private publication member"
    );
    for name in super::HIDDEN {
        assert!(
            !upper.join(name).exists(),
            "hidden/whiteout artifact {name}"
        );
    }
    println!(
        "NAMESPACE_START id={id} inner={inner} outer=managed inventory={} entries={}",
        receipt["inventory"],
        entries.len()
    );
}

fn move_to_legacy(d: &QumaDirs) {
    for root in [d.spt_server.clone(), d.mod_overlay(), d.runtime_upper()] {
        let old = root.join("SPT_Runtime/user/mods");
        let new = root.join("SPT/user/mods");
        std::fs::create_dir_all(new.parent().unwrap()).unwrap();
        std::fs::rename(old, new).unwrap();
    }
    std::fs::remove_file(d.spt_server.join("SPT_Runtime/SPT.Server.deps.json")).unwrap();
    for marker in ["SPT.Server.deps.json", "SPT_Data/configs/core.json"] {
        let p = d.spt_server.join("SPT").join(marker);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, b"{}").unwrap();
    }
    assert_eq!(
        crate::spt::layout::detect_layout(&d.spt_server).unwrap(),
        crate::spt::layout::RuntimeLayout::Legacy
    );
}

fn assert_busy(d: &QumaDirs, id: &str, phase: &str) {
    let e = PolicyOperationGuard::acquire(d, 1).expect_err("competing guard acquired");
    assert_eq!(e.to_string(), "headless policy operation is busy");
    assert!(
        matches!(
            e.downcast_ref::<std::fs::TryLockError>(),
            Some(std::fs::TryLockError::WouldBlock)
        ),
        "wrong guard refusal: {e:#}"
    );
    println!("NAMESPACE_GUARD_HELD id={id} phase={phase} contender=busy");
}

fn replace_link(path: &Path, target: &Path) {
    std::fs::remove_file(path).unwrap();
    std::os::unix::fs::symlink(target, path).unwrap();
    assert_eq!(std::fs::read_link(path).unwrap(), target);
}

fn fifo(path: &Path) {
    use std::os::unix::ffi::OsStrExt;
    let name = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
    assert_eq!(
        unsafe { libc::mkfifo(name.as_ptr(), 0o600) },
        0,
        "owned FIFO creation"
    );
    assert!(std::fs::symlink_metadata(path)
        .unwrap()
        .file_type()
        .is_fifo());
}

async fn run_case(f: super::super::Fixture, spec: Case) {
    let id = spec.id;
    let mut server = OwnedManifest::start();
    let sibling = tempfile::tempdir_in(f.dirs.root.parent().unwrap()).unwrap();
    let result = std::panic::AssertUnwindSafe(async {
        let mut config = crate::config::Config::default();
        config.server_host = Some("127.0.0.1".into());
        config.server_port = Some(server.port);
        config.save(&f.dirs.config_path()).unwrap();
        let spt = crate::spt::server::SptClient::new("127.0.0.1", server.port).unwrap();
        seed(&f.dirs);
        *server.body.lock().unwrap() = CURRENT_BODY;
        if legacy(id) { move_to_legacy(&f.dirs); *server.body.lock().unwrap() = LEGACY_BODY; }
        let queued = f.dirs.root.join("queue/queued.txt");
        std::fs::create_dir_all(queued.parent().unwrap()).unwrap();
        std::fs::write(queued, b"queued sentinel\n").unwrap();
        if excluded(id) {
            let db = f.db.lock();
            let mod_id = db.insert_mod(None, None, "BaseOnly", None, "1", "local", None, None).unwrap();
            let group = db.insert_group("No Headless", "no-headless", "optional", true).unwrap();
            assert_eq!(db.set_mod_group(mod_id, Some(group)).unwrap(), 1);
            db.insert_file(mod_id, "BepInEx/plugins/BaseOnly.dll", Some("05d9d82d90ff93c314d41d347b58076e"), Some(10)).unwrap();
            assert_eq!(db.get_files_for_mod(mod_id).unwrap()[0].file_hash.as_deref(), Some("05d9d82d90ff93c314d41d347b58076e"));
        }
        let policy = PolicySnapshot::load(&f.db.lock()).unwrap();
        let initial = crate::headless::exclusions::test_support::preparation_guard(&f.dirs, 1).unwrap();
        super::super::super::reconcile_private_overlay(&f.dirs, &policy, 1, &initial).unwrap();
        drop(initial);
        lifecycle::start_locked(&f.manager, &f.dirs, &spt, &f.db, 1, crate::headless::exclusions::test_support::preparation_guard(&f.dirs, 1).unwrap()).await.unwrap();
        assert_eq!(server.requests.load(Ordering::SeqCst), 1);
        assert_request_time(&f.dirs, &format!("diagnostic-publication-namespace-{id}"));
        let receipt = std::fs::read(f.dirs.root.join("headless-policy/client-1/preparation.json")).unwrap();
        let guard = crate::headless::exclusions::test_support::preparation_guard(&f.dirs, 1).unwrap();
        guard.validate(&f.dirs, 1).unwrap();
        f.manager.stop("fika-headless-1").await.unwrap();
        assert!(!f.manager.is_running("fika-headless-1").await.unwrap());
        guard.validate(&f.dirs, 1).unwrap();
        assert_busy(&f.dirs, id, "before-mutation");
        let runtime = f.dirs.runtime_upper();
        let mut owned = Vec::<PathBuf>::new();
        match id {
            "ambiguous-runtime-markers" => {
                for marker in ["SPT.Server.deps.json", "SPT_Data/configs/core.json"] {
                    let p = f.dirs.spt_server.join("SPT").join(marker);
                    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
                    std::fs::write(p, b"{}").unwrap();
                    let current = f.dirs.spt_server.join("SPT_Runtime").join(marker);
                    std::fs::create_dir_all(current.parent().unwrap()).unwrap();
                    std::fs::write(current, b"{}").unwrap();
                }
            }
            "legacy-baseline-wrong-root-manifest" => *server.body.lock().unwrap() = WRONG_ROOT_BODY,
            "plugin-contained-symlink" | "patcher-contained-symlink" | "config-default-contained-symlink" | "excluded-plugin-contained-alias" => {
                let leaf = match id {
                    "patcher-contained-symlink" => "BepInEx/patchers/LayerProbe.dll",
                    "config-default-contained-symlink" => "BepInEx/config/publication-default.cfg",
                    "excluded-plugin-contained-alias" => "BepInEx/plugins/BaseOnly.dll",
                    _ => "BepInEx/plugins/OverlayPrecedence.dll",
                };
                let root = if id == "excluded-plugin-contained-alias" { f.dirs.spt_server.clone() } else { runtime.clone() };
                let original = root.join(leaf);
                let target = original.with_file_name("OwnedAliasTarget.dll");
                std::fs::write(&target, std::fs::read(&original).unwrap()).unwrap();
                replace_link(&original, &target);
            }
            "plugin-escaping-symlink" | "bundle-escaping-alias" => {
                let leaf = if id == "bundle-escaping-alias" { "SPT_Runtime/user/mods/LayerProbe/bundles/layer.bundle" } else { "BepInEx/plugins/OverlayPrecedence.dll" };
                let target = sibling.path().join("owned-escape-sentinel");
                std::fs::write(&target, b"owned external sentinel").unwrap();
                replace_link(&runtime.join(leaf), &target);
                owned.push(sibling.path().to_owned());
            }
            "plugin-fifo" | "excluded-plugin-fifo" => {
                let path = if excluded(id) { f.dirs.spt_server.join("BepInEx/plugins/BaseOnly.dll") } else { runtime.join("BepInEx/plugins/OverlayPrecedence.dll") };
                std::fs::remove_file(&path).unwrap();
                fifo(&path);
            }
            "bundle-contained-alias" => {
                let source = runtime.join("SPT_Runtime/user/mods/LayerProbe/bundles/layer.bundle");
                let target = source.with_file_name("owned-target.bundle");
                std::fs::write(&target, b"runtime-bundle\n").unwrap();
                replace_link(&source, &target);
            }
            "private-plugin-directory-alias" => {
                let path = f.dirs.headless_upper(1).join("BepInEx/plugins");
                let retained = f.dirs.root.join("retained-private-plugins");
                std::fs::rename(&path, &retained).unwrap();
                std::os::unix::fs::symlink(&retained, &path).unwrap();
                owned.push(retained);
            }
            "published-bytes-mutate-during-verified-copy" => {
                let path = runtime.join("BepInEx/plugins/MutationProbe.dll");
                let bytes = vec![120u8; 196608];
                assert_eq!(format!("{:x}", sha2::Sha256::digest(&bytes)), MUTATION_INITIAL);
                let mut tuples = BTreeMap::new();
                for (destination, literal, hash) in OUTPUT {
                    let source = if destination.ends_with("/user/cache/bundles/D38961F8/layer.bundle") {
                        "SPT_Runtime/user/mods/LayerProbe/bundles/layer.bundle"
                    } else {
                        destination
                    };
                    tuples.insert(destination, (source, hash, literal.len() as u64));
                }
                tuples.insert("BepInEx/plugins/MutationProbe.dll", ("BepInEx/plugins/MutationProbe.dll", MUTATION_INITIAL, 196608));
                let mut identity = sha2::Sha256::new();
                for (destination, (source, hash, size)) in tuples {
                    identity.update(destination.as_bytes());
                    identity.update([0]);
                    identity.update(source.as_bytes());
                    identity.update([0]);
                    identity.update(hash.as_bytes());
                    identity.update(size.to_le_bytes());
                }
                assert_eq!(format!("{:x}", identity.finalize()), "2f13f475ca370f91eb5e039268dbc8f495a9f76e6622b6c94cadcbcff1a872d5");
                std::fs::write(path, bytes).unwrap();
            }
            "held-source-root-replaced-before-read" | "current-runtime-control" | "legacy-runtime-control" => (),
            _ => unreachable!(),
        }
        guard.validate(&f.dirs, 1).unwrap();
        assert_busy(&f.dirs, id, "before-second-start");
        let prior_trace = trace(&f.dirs);
        let requests = server.requests.load(Ordering::SeqCst);
        assert_eq!(requests, 1);
        let mut before;
        let outcome = if id == "held-source-root-replaced-before-read" {
            let (entered, release) = crate::headless::provisioning::inventory_probe::arm();
            let manager = f.manager.clone();
            let dirs = f.dirs.clone();
            let db = f.db.clone();
            let held = guard.clone();
            let task = tokio::spawn(async move { lifecycle::start_locked(&manager, &dirs, &spt, &db, 1, held).await });
            entered.recv_timeout(std::time::Duration::from_secs(8)).expect("real inventory did not bind before root replacement");
            let retained = f.dirs.root.join("retained-runtime-publication");
            std::fs::rename(&runtime, &retained).unwrap();
            std::fs::create_dir(&runtime).unwrap();
            std::fs::write(runtime.join("replacement-sentinel"), b"replacement publication").unwrap();
            let old_identity = std::fs::symlink_metadata(&retained).unwrap();
            let new_identity = std::fs::symlink_metadata(&runtime).unwrap();
            assert_ne!((old_identity.dev(), old_identity.ino()), (new_identity.dev(), new_identity.ino()));
            owned.push(retained);
            before = Some(special_snapshot(&f.dirs, &owned.iter().map(PathBuf::as_path).collect::<Vec<_>>()));
            release.send(()).unwrap();
            task.await.unwrap()
        } else if id == "published-bytes-mutate-during-verified-copy" {
            before = Some(special_snapshot(&f.dirs, &[]));
            let (entered, release) = crate::headless::provisioning::copy_probe::arm(false);
            let manager = f.manager.clone();
            let dirs = f.dirs.clone();
            let db = f.db.clone();
            let held = guard.clone();
            let task = tokio::spawn(async move { lifecycle::start_locked(&manager, &dirs, &spt, &db, 1, held).await });
            entered.recv_timeout(std::time::Duration::from_secs(8)).expect("actual copy did not reach 64KiB");
            let temp = crate::headless::exclusions::test_support::preparation_temporary(
                &f.dirs.headless_upper(1),
            ).expect("paused copy temporary missing");
            assert_eq!(std::fs::metadata(&temp).unwrap().len(), 65536, "copy probe was not at first 64KiB");
            let source = runtime.join("BepInEx/plugins/MutationProbe.dll");
            let mut file = std::fs::OpenOptions::new().write(true).open(&source).unwrap();
            file.seek(SeekFrom::Start(65536)).unwrap();
            file.write_all(&[121]).unwrap();
            file.sync_all().unwrap();
            let mut changed = std::fs::read(&source).unwrap();
            assert_eq!(changed[65536], 121);
            assert_eq!(format!("{:x}", sha2::Sha256::digest(&changed)), MUTATION_CHANGED);
            let expected = before.as_mut().unwrap();
            expected.0.0.insert(source.strip_prefix(&f.dirs.root).unwrap().to_owned(), (std::fs::symlink_metadata(&source).unwrap().mode(), changed.clone()));
            expected.1.get_mut(&source).unwrap().bytes = std::mem::take(&mut changed);
            println!("NAMESPACE_COPY_BOUNDARY id={id} copied=65536 source_offset=65536 initial_sha256={MUTATION_INITIAL} mutated_sha256={MUTATION_CHANGED} expected_initial_inventory=2f13f475ca370f91eb5e039268dbc8f495a9f76e6622b6c94cadcbcff1a872d5");
            release.send(()).unwrap();
            let result = task.await.unwrap();
            assert!(!temp.exists(), "only exact producer temporary must be removed");
            assert!(!f.dirs.headless_upper(1).join("BepInEx/plugins/MutationProbe.dll").exists());
            result
        } else {
            before = Some(special_snapshot(&f.dirs, &owned.iter().map(PathBuf::as_path).collect::<Vec<_>>()));
            lifecycle::start_locked(&f.manager, &f.dirs, &spt, &f.db, 1, guard.clone()).await
        };
        let actual = outcome.as_ref().err().map(|e| format!("{e:#}")).unwrap_or_else(|| "started".into());
        let after_trace = trace(&f.dirs);
        let delta = &after_trace[prior_trace.len()..];
        let second_https = server.requests.load(Ordering::SeqCst) - requests;
        assert_eq!(second_https, 1, "case={id} missing independent HTTPS request: {actual}");
        let served = server.served.lock().unwrap().clone();
        assert_eq!(served.len(), 2, "case={id} HTTPS response observation incomplete");
        let baseline_body = if legacy(id) { LEGACY_BODY } else { CURRENT_BODY };
        let second_body = if id == "legacy-baseline-wrong-root-manifest" { WRONG_ROOT_BODY } else { baseline_body };
        assert_eq!(served[0], (format!("{:x}", sha2::Sha256::digest(baseline_body.as_bytes())), baseline_body.len()));
        assert_eq!(served[1], (format!("{:x}", sha2::Sha256::digest(second_body.as_bytes())), second_body.len()));
        if spec.kind == "positive" {
            outcome.unwrap_or_else(|e| panic!("case={id} control refused: {e:#}"));
            assert_eq!(delta.iter().filter(|s| s.contains("/start")).count(), 1);
            assert_request_time(&f.dirs, &format!("diagnostic-publication-namespace-{id}"));
        } else {
            let error = outcome.expect_err("invalid namespace started");
            assert!(format!("{error:#}").contains(spec.context), "case={id} phase={} wrong refusal: {error:#}", spec.phase);
            assert!(delta.iter().all(|s| s == "GET /containers/fika-headless-1/json HTTP/1.1"), "case={id} Docker write after refusal: {delta:?}");
            assert_eq!(std::fs::read(f.dirs.root.join("headless-policy/client-1/preparation.json")).unwrap(), receipt);
        }
        let after = special_snapshot(&f.dirs, &owned.iter().map(PathBuf::as_path).collect::<Vec<_>>());
        if id == "held-source-root-replaced-before-read" {
            let before_roots = &before.as_ref().unwrap().1;
            for (role, path) in [
                ("publication-base", f.dirs.spt_server.clone()),
                ("publication-mod-overlay", f.dirs.mod_overlay()),
                ("replacement-source-root", runtime.clone()),
                ("retained-source-root", f.dirs.root.join("retained-runtime-publication")),
            ] {
                let initial = before_roots[&path].root_identity;
                assert!(initial.is_some(), "missing protected root identity: {role}");
                assert_eq!(initial, after.1[&path].root_identity, "root identity changed during ordinary start: {role}");
                println!("N1_CONSUMER_ROOT_PRESERVED role={role} dev={} ino={}", initial.unwrap().0, initial.unwrap().1);
            }
        }
        assert_eq!(before.unwrap(), after, "case={id} changed protected state after intentional setup");
        guard.validate(&f.dirs, 1).unwrap();
        assert_busy(&f.dirs, id, "after-second-outcome");
        assert_busy(&f.dirs, id, "before-release");
        println!("NAMESPACE_WITNESS id={id} kind={} phase={} actual={actual:?} baseline_start=1 stop=1 second_https={second_https} served_sha256={} served_size={} second_start={} receipt_preserved=true snapshot_preserved=true guard_phases=4 trace={delta:?}", spec.kind, spec.phase, served[1].0, served[1].1, usize::from(spec.kind == "positive"));
        drop(guard);
    }).catch_unwind().await;
    let joined = server.stop_join();
    let closed = std::net::TcpStream::connect(("127.0.0.1", server.port)).is_err();
    let sibling_closed = sibling.close();
    println!(
        "NAMESPACE_HTTPS_CLEANUP id={id} joined={} closed={closed} sibling_removed={}",
        joined.is_ok(),
        sibling_closed.is_ok()
    );
    assert!(
        joined.is_ok() && closed && sibling_closed.is_ok(),
        "namespace owned HTTPS/sibling cleanup failed"
    );
    if let Err(panic) = result {
        std::panic::resume_unwind(panic);
    }
}

const DESCRIPTOR_PATH: &str = "BepInEx/plugins/DescriptorTiming.dll";
const DESCRIPTOR_SHA256: &str = "7c30a2f67ab6b95ac06d18c13eb5a15840d7234df4a727e3726c21be32381953";
const APPEARING_SHA256: &str = "8bf0c0c1c8f96a3545e2b8121dfcb5accba4bc0c499fa4d62682551f6db5b08c";

fn assert_missing_runtime_upper(path: &Path) {
    match std::fs::symlink_metadata(path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        other => panic!("higher publication root was not absent: {other:?}"),
    }
}

fn descriptor_shape(root: &Path) -> BTreeMap<PathBuf, (u32, Vec<u8>)> {
    fn visit(root: &Path, path: &Path, entries: &mut BTreeMap<PathBuf, (u32, Vec<u8>)>) {
        let meta = std::fs::symlink_metadata(path).unwrap();
        assert!(
            meta.is_dir() || meta.is_file(),
            "descriptor fixture has special entry"
        );
        entries.insert(
            path.strip_prefix(root).unwrap().to_owned(),
            (
                meta.mode(),
                if meta.is_file() {
                    std::fs::read(path).unwrap()
                } else {
                    Vec::new()
                },
            ),
        );
        if meta.is_dir() {
            for entry in std::fs::read_dir(path).unwrap() {
                visit(root, &entry.unwrap().path(), entries);
            }
        }
    }
    let mut entries = BTreeMap::new();
    visit(root, root, &mut entries);
    entries
}

fn descriptor_sentinels(dirs: &QumaDirs) -> Vec<(PathBuf, Vec<u8>, u64, u64)> {
    [
        dirs.headless_upper(1)
            .join("BepInEx/config/com.fika.core.cfg"),
        dirs.headless_overlay(1).join("wine-prefix/user.reg"),
        dirs.headless_upper(1).join("user/profiles/profile.json"),
        dirs.root.join("unrelated/private.txt"),
        dirs.root.join("queue/queued.txt"),
        dirs.spt_server.join("shared-publication.txt"),
    ]
    .into_iter()
    .map(|path| {
        let meta = std::fs::symlink_metadata(&path).unwrap();
        (
            path.clone(),
            std::fs::read(&path).unwrap(),
            meta.dev(),
            meta.ino(),
        )
    })
    .collect()
}

pub(crate) fn assert_descriptor_start(dirs: &QumaDirs) {
    let receipt: serde_json::Value = serde_json::from_slice(
        &std::fs::read(dirs.root.join("headless-policy/client-1/preparation.json")).unwrap(),
    )
    .unwrap();
    let bytes = std::fs::read(dirs.headless_upper(1).join(DESCRIPTOR_PATH)).unwrap();
    assert_eq!(bytes, vec![120; 196608], "incomplete descriptor at /start");
    assert_eq!(receipt["version"], 2);
    assert_eq!(receipt["files"].as_object().unwrap().len(), 1);
    assert_eq!(
        receipt["files"][DESCRIPTOR_PATH]["digest"],
        DESCRIPTOR_SHA256
    );
    assert_eq!(receipt["files"][DESCRIPTOR_PATH]["size"], 196608);
    let upper = std::fs::metadata(dirs.headless_upper(1)).unwrap();
    assert_eq!(receipt["upper_dev"], upper.dev());
    assert_eq!(receipt["upper_ino"], upper.ino());
    println!("DESCRIPTOR_START receipt=v2 entries=1 payload_sha256={DESCRIPTOR_SHA256}");
}

pub(crate) fn assert_descriptor_trace(case: &str, lines: &[String]) {
    assert!(
        lines.iter().all(|line| {
            line == "GET /containers/fika-headless-1/json HTTP/1.1"
                || line == "POST /containers/fika-headless-1/start HTTP/1.1"
        }),
        "unexpected descriptor Docker operation: {lines:?}"
    );
    let starts = lines.iter().filter(|line| line.contains("/start")).count();
    assert_eq!(
        starts,
        usize::from(matches!(
            case,
            "descriptor-no-replacement-runtime-upper-control"
                | "descriptor-missing-runtime-upper-control"
        )),
        "descriptor start count: {lines:?}"
    );
    assert!(lines.iter().filter(|line| line.contains("/json")).count() >= 1);
}

async fn run_descriptor_case(f: super::super::Fixture, case: &'static str, replacement: bool) {
    let mut server = OwnedManifest::start();
    let result = std::panic::AssertUnwindSafe(async {
        *server.body.lock().unwrap() = "[]";
        let mut config = crate::config::Config::default();
        config.server_host = Some("127.0.0.1".into());
        config.server_port = Some(server.port);
        config.save(&f.dirs.config_path()).unwrap();
        let spt = crate::spt::server::SptClient::new("127.0.0.1", server.port).unwrap();

        // Deliberate minimal publication before the independent baseline:
        // no seven-file seed, no prior successful preparation receipt.
        let runtime = f.dirs.runtime_upper();
        let source = runtime.join(DESCRIPTOR_PATH);
        std::fs::create_dir_all(source.parent().unwrap()).unwrap();
        let bytes = vec![120u8; 196608];
        assert_eq!(format!("{:x}", sha2::Sha256::digest(&bytes)), DESCRIPTOR_SHA256);
        std::fs::write(&source, &bytes).unwrap();
        let marker = f.dirs.spt_server.join("SPT_Runtime/SPT.Server.deps.json");
        std::fs::create_dir_all(marker.parent().unwrap()).unwrap();
        std::fs::write(marker, b"{}").unwrap();
        for (path, contents) in [
            (f.dirs.headless_upper(1).join("BepInEx/config/com.fika.core.cfg"), b"[Network]\nUDPPort = 9201\n".as_slice()),
            (f.dirs.headless_overlay(1).join("wine-prefix/user.reg"), b"operator wine\n".as_slice()),
            (f.dirs.headless_upper(1).join("user/profiles/profile.json"), b"operator profile\n".as_slice()),
            (f.dirs.root.join("unrelated/private.txt"), b"unrelated\n".as_slice()),
            (f.dirs.root.join("queue/queued.txt"), b"queued\n".as_slice()),
            (f.dirs.spt_server.join("shared-publication.txt"), b"shared\n".as_slice()),
        ] {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, contents).unwrap();
        }
        let policy = PolicySnapshot::load(&f.db.lock()).unwrap();
        let guard = crate::headless::exclusions::test_support::preparation_guard(&f.dirs, 1).unwrap();
        super::super::super::reconcile_private_overlay(&f.dirs, &policy, 1, &guard).unwrap();
        let receipt = f.dirs.root.join("headless-policy/client-1/preparation.json");
        let target = f.dirs.headless_upper(1).join(DESCRIPTOR_PATH);
        assert!(!receipt.exists() && !target.exists(), "not a fresh stopped client");
        let root_meta = std::fs::metadata(&runtime).unwrap();
        let source_meta = std::fs::metadata(&source).unwrap();
        let root_id = (root_meta.dev(), root_meta.ino());
        let source_id = (source_meta.dev(), source_meta.ino());
        let original_shape = descriptor_shape(&runtime);
        assert_eq!(original_shape.len(), 4, "minimal publication has extra entries");
        let sentinels = descriptor_sentinels(&f.dirs);
        let base_shape = descriptor_shape(&f.dirs.headless_base);
        let mod_shape = descriptor_shape(&f.dirs.mod_overlay());
        assert_busy(&f.dirs, case, "before-start");

        let (entered, release) = crate::headless::provisioning::copy_probe::arm(false);
        let manager = f.manager.clone();
        let dirs = f.dirs.clone();
        let db = f.db.clone();
        let held = guard.clone();
        let task = tokio::spawn(async move {
            lifecycle::start_locked(&manager, &dirs, &spt, &db, 1, held).await
        });
        let arrival = entered.recv_timeout(std::time::Duration::from_secs(8));
        let retained = f.dirs.root.join("retained-descriptor-runtime-upper");
        let actor = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            arrival.expect("actual opened-source copy did not reach first write");
            assert_busy(&f.dirs, case, "at-first-write");
            let temporary = crate::headless::exclusions::test_support::preparation_temporary(
                &f.dirs.headless_upper(1),
            ).expect("paused copy temporary missing");
            let prefix = std::fs::read(&temporary).unwrap();
            assert_eq!(prefix.len(), 65536, "not the actual first chunk");
            assert_eq!(prefix, bytes[..65536]);
            assert_eq!(std::fs::read(&source).unwrap(), bytes);
            let observed = std::fs::metadata(&source).unwrap();
            assert_eq!((observed.dev(), observed.ino()), source_id);
            println!("DESCRIPTOR_BOUNDARY id={case} copied=65536 source_sha256={DESCRIPTOR_SHA256} source_dev={} source_ino={} root_dev={} root_ino={}", source_id.0, source_id.1, root_id.0, root_id.1);
            if replacement {
                std::fs::rename(&runtime, &retained).unwrap();
                std::fs::create_dir_all(source.parent().unwrap()).unwrap();
                std::fs::write(&source, &bytes).unwrap();
                let new_root = std::fs::metadata(&runtime).unwrap();
                assert_ne!(root_id, (new_root.dev(), new_root.ino()));
                assert_eq!(descriptor_shape(&retained), original_shape);
                assert_eq!(descriptor_shape(&runtime), original_shape);
                let old_source = std::fs::metadata(retained.join(DESCRIPTOR_PATH)).unwrap();
                assert_eq!((old_source.dev(), old_source.ino()), source_id);
                println!("DESCRIPTOR_REPLACEMENT id={case} old_dev={} old_ino={} new_dev={} new_ino={} old_source_retained=true identical_shape=true", root_id.0, root_id.1, new_root.dev(), new_root.ino());
            }
        }));
        // Release the owned blocker even when an actor assertion fails.
        let released = release.send(());
        let outcome = task.await.unwrap();
        if let Err(panic) = actor {
            std::panic::resume_unwind(panic);
        }
        released.expect("copy probe receiver disappeared");
        assert_busy(&f.dirs, case, "after-outcome");
        assert_eq!(server.requests.load(Ordering::SeqCst), 1);
        assert_eq!(*server.served.lock().unwrap(), vec![(format!("{:x}", sha2::Sha256::digest(b"[]")), 2)]);
        let current = std::fs::metadata(&runtime).unwrap();
        assert_eq!(descriptor_shape(&runtime), original_shape);
        if replacement {
            assert_ne!(root_id, (current.dev(), current.ino()));
            assert_eq!(descriptor_shape(&retained), original_shape);
        } else {
            assert_eq!(root_id, (current.dev(), current.ino()));
        }
        assert_eq!(descriptor_shape(&f.dirs.headless_base), base_shape);
        assert_eq!(descriptor_shape(&f.dirs.mod_overlay()), mod_shape);
        assert_eq!(descriptor_sentinels(&f.dirs), sentinels);
        let trace = trace(&f.dirs);
        let starts = trace.iter().filter(|line| line.contains("/start")).count();
        let temporary = crate::headless::exclusions::test_support::preparation_temporary(
            &f.dirs.headless_upper(1),
        );
        let temp_absent = temporary.is_none();
        let target_present = target.exists();
        let receipt_present = receipt.exists();
        let actual = outcome.as_ref().err().map_or_else(
            || "started".to_owned(), |error| format!("{error:#}"),
        );
        println!("DESCRIPTOR_WITNESS id={case} result={actual:?} starts={starts} manifest_requests=1 source_generation_changed={replacement} target_present={target_present} receipt_present={receipt_present} temporary_absent={temp_absent} sentinels_preserved=true roots_preserved=true guard_phases=3 trace={trace:?}");
        assert!(temp_absent, "owned temporary not cleaned");
        if replacement {
            assert!(outcome.as_ref().err().is_some_and(|error| {
                let text = format!("{error:#}");
                text.contains("filesystem scope directory was replaced")
                    || text.contains("publication root generation")
            }) && starts == 0 && !target_present && !receipt_present,
                "publication root generation replacement escaped the in-flight copy: result={actual:?} starts={starts} target_present={target_present} receipt_present={receipt_present}");
        } else {
            outcome.unwrap();
            assert_eq!(starts, 1);
            assert!(target_present && receipt_present);
            assert_descriptor_start(&f.dirs);
        }
        drop(guard);
    }).catch_unwind().await;
    let joined = server.stop_join();
    let closed = std::net::TcpStream::connect(("127.0.0.1", server.port)).is_err();
    println!(
        "DESCRIPTOR_HTTPS_CLEANUP id={case} joined={} closed={closed}",
        joined.is_ok()
    );
    assert!(
        joined.is_ok() && closed,
        "owned manifest server cleanup failed"
    );
    if let Err(panic) = result {
        std::panic::resume_unwind(panic);
    }
}

#[test]
fn source_generation_mid_copy_no_replacement_control() {
    const NAME: &str = "headless::exclusions::test_support::publication::namespace::source_generation_mid_copy_no_replacement_control";
    const CASE: &str = "descriptor-no-replacement-runtime-upper-control";
    super::super::run(NAME, CASE, |f| async move {
        run_descriptor_case(f, CASE, false).await
    });
}

#[test]
fn source_generation_mid_copy_replacement_refuses() {
    const NAME: &str = "headless::exclusions::test_support::publication::namespace::source_generation_mid_copy_replacement_refuses";
    const CASE: &str = "descriptor-mid-copy-runtime-upper-refusal";
    super::super::run(NAME, CASE, |f| async move {
        run_descriptor_case(f, CASE, true).await
    });
}

async fn run_missing_root_case(f: super::super::Fixture, case: &'static str, appears: bool) {
    let mut server = OwnedManifest::start();
    let result = std::panic::AssertUnwindSafe(async {
        *server.body.lock().unwrap() = "[]";
        let mut config = crate::config::Config::default();
        config.server_host = Some("127.0.0.1".into());
        config.server_port = Some(server.port);
        config.save(&f.dirs.config_path()).unwrap();
        let spt = crate::spt::server::SptClient::new("127.0.0.1", server.port).unwrap();

        let runtime = f.dirs.runtime_upper();
        assert_missing_runtime_upper(&runtime);
        let lower_root = f.dirs.mod_overlay();
        let lower = lower_root.join(DESCRIPTOR_PATH);
        std::fs::create_dir_all(lower.parent().unwrap()).unwrap();
        let original = vec![120u8; 196608];
        let appearing = vec![121u8; 196608];
        assert_eq!(format!("{:x}", sha2::Sha256::digest(&original)), DESCRIPTOR_SHA256);
        assert_eq!(format!("{:x}", sha2::Sha256::digest(&appearing)), APPEARING_SHA256);
        std::fs::write(&lower, &original).unwrap();
        let marker = f.dirs.spt_server.join("SPT_Runtime/SPT.Server.deps.json");
        std::fs::create_dir_all(marker.parent().unwrap()).unwrap();
        std::fs::write(marker, b"{}").unwrap();
        for (path, contents) in [
            (f.dirs.headless_upper(1).join("BepInEx/config/com.fika.core.cfg"), b"[Network]\nUDPPort = 9201\n".as_slice()),
            (f.dirs.headless_overlay(1).join("wine-prefix/user.reg"), b"operator wine\n".as_slice()),
            (f.dirs.headless_upper(1).join("user/profiles/profile.json"), b"operator profile\n".as_slice()),
            (f.dirs.root.join("unrelated/private.txt"), b"unrelated\n".as_slice()),
            (f.dirs.root.join("queue/queued.txt"), b"queued\n".as_slice()),
            (f.dirs.spt_server.join("shared-publication.txt"), b"shared\n".as_slice()),
        ] {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, contents).unwrap();
        }
        let policy = PolicySnapshot::load(&f.db.lock()).unwrap();
        let guard = crate::headless::exclusions::test_support::preparation_guard(&f.dirs, 1).unwrap();
        super::super::super::reconcile_private_overlay(&f.dirs, &policy, 1, &guard).unwrap();
        let receipt = f.dirs.root.join("headless-policy/client-1/preparation.json");
        let target = f.dirs.headless_upper(1).join(DESCRIPTOR_PATH);
        assert!(!receipt.exists() && !target.exists(), "not a fresh stopped client");
        assert_missing_runtime_upper(&runtime);
        let lower_root_meta = std::fs::symlink_metadata(&lower_root).unwrap();
        let lower_meta = std::fs::symlink_metadata(&lower).unwrap();
        assert!(lower_root_meta.is_dir() && lower_meta.is_file());
        let lower_root_id = (lower_root_meta.dev(), lower_root_meta.ino(), lower_root_meta.mode());
        let lower_id = (lower_meta.dev(), lower_meta.ino(), lower_meta.mode());
        let lower_shape = descriptor_shape(&lower_root);
        assert_eq!(lower_shape.len(), 4, "minimal lower publication has extra entries");
        let base_shape = descriptor_shape(&f.dirs.headless_base);
        let sentinels = descriptor_sentinels(&f.dirs);
        assert_busy(&f.dirs, case, "before-start");

        let (entered, release) = crate::headless::provisioning::copy_probe::arm(false);
        let manager = f.manager.clone();
        let dirs = f.dirs.clone();
        let db = f.db.clone();
        let held = guard.clone();
        let task = tokio::spawn(async move {
            lifecycle::start_locked(&manager, &dirs, &spt, &db, 1, held).await
        });
        let arrival = entered.recv_timeout(std::time::Duration::from_secs(8));
        let mut higher_baseline = None;
        let actor = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            arrival.expect("actual lower-source copy did not reach first write");
            assert_busy(&f.dirs, case, "at-first-write");
            assert_missing_runtime_upper(&runtime);
            let temporary = crate::headless::exclusions::test_support::preparation_temporary(
                &f.dirs.headless_upper(1),
            ).expect("paused copy temporary missing");
            let prefix = std::fs::read(&temporary).unwrap();
            assert_eq!(prefix.len(), 65536, "not the actual first chunk");
            assert_eq!(prefix, original[..65536]);
            assert_eq!(std::fs::read(&lower).unwrap(), original);
            let observed_root = std::fs::symlink_metadata(&lower_root).unwrap();
            let observed_source = std::fs::symlink_metadata(&lower).unwrap();
            assert_eq!((observed_root.dev(), observed_root.ino(), observed_root.mode()), lower_root_id);
            assert_eq!((observed_source.dev(), observed_source.ino(), observed_source.mode()), lower_id);
            println!("APPEARANCE_BOUNDARY id={case} copied=65536 lower_sha256={DESCRIPTOR_SHA256} lower_root={lower_root_id:?} lower_source={lower_id:?} higher_absent=true");
            if appears {
                let higher = runtime.join(DESCRIPTOR_PATH);
                std::fs::create_dir_all(higher.parent().unwrap()).unwrap();
                std::fs::write(&higher, &appearing).unwrap();
                let root_meta = std::fs::symlink_metadata(&runtime).unwrap();
                let source_meta = std::fs::symlink_metadata(&higher).unwrap();
                assert!(root_meta.is_dir() && source_meta.is_file());
                assert_ne!((root_meta.dev(), root_meta.ino()), (lower_root_id.0, lower_root_id.1));
                assert_ne!((source_meta.dev(), source_meta.ino()), (lower_id.0, lower_id.1));
                assert_eq!(std::fs::read(&higher).unwrap(), appearing);
                let shape = descriptor_shape(&runtime);
                assert_eq!(shape.len(), 4);
                assert_eq!(descriptor_shape(&lower_root), lower_shape);
                higher_baseline = Some(((root_meta.dev(), root_meta.ino(), root_meta.mode()),
                    (source_meta.dev(), source_meta.ino(), source_meta.mode()), shape));
                println!("APPEARANCE_CREATED id={case} higher_root=({}, {}, {}) higher_source=({}, {}, {}) higher_sha256={APPEARING_SHA256} lower_sha256={DESCRIPTOR_SHA256} shadows_same_logical_path=true", root_meta.dev(), root_meta.ino(), root_meta.mode(), source_meta.dev(), source_meta.ino(), source_meta.mode());
            }
        }));
        let released = release.send(());
        let outcome = task.await.unwrap();
        if let Err(panic) = actor {
            std::panic::resume_unwind(panic);
        }
        released.expect("copy probe receiver disappeared");
        assert_busy(&f.dirs, case, "after-outcome");
        assert_eq!(server.requests.load(Ordering::SeqCst), 1);
        assert_eq!(*server.served.lock().unwrap(), vec![(format!("{:x}", sha2::Sha256::digest(b"[]")), 2)]);
        let observed_root = std::fs::symlink_metadata(&lower_root).unwrap();
        let observed_source = std::fs::symlink_metadata(&lower).unwrap();
        assert_eq!((observed_root.dev(), observed_root.ino(), observed_root.mode()), lower_root_id);
        assert_eq!((observed_source.dev(), observed_source.ino(), observed_source.mode()), lower_id);
        assert_eq!(descriptor_shape(&lower_root), lower_shape);
        assert_eq!(descriptor_shape(&f.dirs.headless_base), base_shape);
        assert_eq!(descriptor_sentinels(&f.dirs), sentinels);
        if appears {
            let (root_id, source_id, shape) = higher_baseline.unwrap();
            let root_meta = std::fs::symlink_metadata(&runtime).unwrap();
            let source_meta = std::fs::symlink_metadata(runtime.join(DESCRIPTOR_PATH)).unwrap();
            assert_eq!((root_meta.dev(), root_meta.ino(), root_meta.mode()), root_id);
            assert_eq!((source_meta.dev(), source_meta.ino(), source_meta.mode()), source_id);
            assert_eq!(descriptor_shape(&runtime), shape);
            assert_eq!(std::fs::read(runtime.join(DESCRIPTOR_PATH)).unwrap(), appearing);
        } else {
            assert_missing_runtime_upper(&runtime);
        }
        let trace = trace(&f.dirs);
        let starts = trace.iter().filter(|line| line.contains("/start")).count();
        let temporary = crate::headless::exclusions::test_support::preparation_temporary(
            &f.dirs.headless_upper(1),
        );
        let temporary_absent = temporary.is_none();
        let target_present = target.exists();
        let receipt_present = receipt.exists();
        let actual = outcome.as_ref().err().map_or_else(
            || "started".to_owned(), |error| format!("{error:#}"),
        );
        println!("APPEARANCE_WITNESS id={case} result={actual:?} starts={starts} manifest_requests=1 higher_appeared={appears} target_present={target_present} receipt_present={receipt_present} temporary_absent={temporary_absent} lower_preserved=true higher_preserved=true sentinels_preserved=true guard_phases=3 trace={trace:?}");
        assert!(temporary_absent, "owned temporary not cleaned");
        if appears {
            assert!(outcome.as_ref().err().is_some_and(|error| {
                let text = format!("{error:#}");
                text.contains("publication") || text.contains("layer")
            }) && starts == 0 && !target_present && !receipt_present,
                "higher publication root appearance escaped the in-flight copy: result={actual:?} starts={starts} target_present={target_present} receipt_present={receipt_present}");
        } else {
            outcome.unwrap();
            assert_eq!(starts, 1);
            assert!(target_present && receipt_present);
            assert_descriptor_start(&f.dirs);
        }
        drop(guard);
    }).catch_unwind().await;
    let joined = server.stop_join();
    let closed = std::net::TcpStream::connect(("127.0.0.1", server.port)).is_err();
    println!(
        "APPEARANCE_HTTPS_CLEANUP id={case} joined={} closed={closed}",
        joined.is_ok()
    );
    assert!(
        joined.is_ok() && closed,
        "appearance owned HTTPS cleanup failed"
    );
    if let Err(panic) = result {
        std::panic::resume_unwind(panic);
    }
}

#[test]
fn source_generation_mid_copy_missing_root_control() {
    const NAME: &str = "headless::exclusions::test_support::publication::namespace::source_generation_mid_copy_missing_root_control";
    const CASE: &str = "descriptor-missing-runtime-upper-control";
    super::super::run(NAME, CASE, |f| async move {
        run_missing_root_case(f, CASE, false).await
    });
}

#[test]
fn source_generation_mid_copy_higher_root_appearance_refuses() {
    const NAME: &str = "headless::exclusions::test_support::publication::namespace::source_generation_mid_copy_higher_root_appearance_refuses";
    const CASE: &str = "descriptor-runtime-upper-appears-mid-copy-refusal";
    super::super::run(NAME, CASE, |f| async move {
        run_missing_root_case(f, CASE, true).await
    });
}
