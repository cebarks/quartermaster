//! Owned, unconfigured creation through the two real preparation/start phases.
use super::{
    assert_request_time_with_filter, preserved_path, seed, trace, Fixture, OwnedManifest, OUTPUT,
    PRESERVED,
};
use crate::{dirs::QumaDirs, headless::exclusions::PolicyOperationGuard};
use futures_util::FutureExt;
use sha2::Digest;
use std::{
    collections::{BTreeMap, BTreeSet},
    os::unix::fs::MetadataExt,
    path::PathBuf,
    sync::atomic::Ordering,
};

const PREFIX: &str = "cold-publication-";
const CASES: [&str; 6] = [
    "owned-cold-unconfigured-two-payload-boots",
    "owned-cold-managed-source-missing",
    "owned-cold-managed-source-mismatch",
    "owned-cold-first-manifest-invalid",
    "owned-cold-second-manifest-invalid",
    "owned-cold-between-boots-invalid-policy",
];
pub(crate) const GENERATED: &[u8] = b"[Network]\nUDP Port = 0\n";
const PATCHED: &[u8] = b"[Network]\nUDP Port = 9201\n";
const MANAGED: &str = "EscapeFromTarkov_Data/Managed/ModDependency.dll";
const EXCLUDED_MANAGED: &str = "EscapeFromTarkov_Data/Managed/ExcludedDependency.dll";

pub(super) fn expected_inventory() -> String {
    let mut definitions: BTreeMap<&str, (&str, &[u8])> = super::OUTPUT
        .iter()
        .map(|(destination, bytes, _)| {
            let source = if destination.starts_with("SPT_Runtime/user/cache/bundles/") {
                "SPT_Runtime/user/mods/LayerProbe/bundles/layer.bundle"
            } else {
                *destination
            };
            (*destination, (source, bytes.as_bytes()))
        })
        .collect();
    definitions.insert(MANAGED, (MANAGED, b"mod dependency"));
    let mut identity = sha2::Sha256::new();
    for (destination, (source, bytes)) in definitions {
        identity.update(destination.as_bytes());
        identity.update([0]);
        identity.update(source.as_bytes());
        identity.update([0]);
        identity.update(format!("{:x}", sha2::Sha256::digest(bytes)).as_bytes());
        identity.update((bytes.len() as u64).to_le_bytes());
    }
    format!("{:x}", identity.finalize())
}
// An operator-owned, already valid registry: setup must leave it untouched.
pub(crate) const WINE_REGISTRY: &[u8] = br#"WINE REGISTRY Version 2
;; Fixture operator registry, not a generated setup result
#arch=win64

[Software\\Wine\\DllOverrides]
"winhttp"="native,builtin"

[Software\\Microsoft\\Windows\\CurrentVersion\\Internet Settings]
"ProxyEnable"=dword:00000000

[Software\\Operator\\Preserved]
"Sentinel"="cold-owner"
"#;

fn wine_identity(d: &QumaDirs) -> (u64, u64, u32) {
    let path = d.headless_wine_prefix(1).join("user.reg");
    let m = std::fs::symlink_metadata(&path).unwrap();
    assert!(m.is_file() && !m.file_type().is_symlink());
    (m.dev(), m.ino(), m.mode())
}

pub(crate) fn assert_wine(d: &QumaDirs) {
    let identity: (u64, u64, u32) =
        serde_json::from_slice(&std::fs::read(d.root.join("cold-wine-identity.json")).unwrap())
            .unwrap();
    assert_eq!(
        wine_identity(d),
        identity,
        "original Wine file identity/mode"
    );
    assert_eq!(
        std::fs::read(d.headless_wine_prefix(1).join("user.reg")).unwrap(),
        WINE_REGISTRY,
        "original operator Wine registry bytes"
    );
}

pub(crate) fn wine_witness(d: &QumaDirs, case: &str, phase: &str) {
    assert_wine(d);
    let (dev, ino, mode) = wine_identity(d);
    let actual = std::fs::read(d.headless_wine_prefix(1).join("user.reg")).unwrap();
    println!("COLD_WINE case={case} phase={phase} dev={dev} ino={ino} mode={mode} size={} sha256={:x} preserved=true",
        actual.len(), sha2::Sha256::digest(&actual));
}

pub(crate) fn held(d: &QumaDirs, phase: &str) {
    let error =
        PolicyOperationGuard::acquire(d, 1).expect_err("cold creation guard released early");
    assert!(
        error.chain().any(|e| e
            .downcast_ref::<std::fs::TryLockError>()
            .is_some_and(|e| matches!(e, std::fs::TryLockError::WouldBlock))),
        "cold guard was not typed WouldBlock at {phase}: {error:#}"
    );
    println!("COLD_GUARD phase={phase} typed=WouldBlock");
}
fn held_original(d: &QumaDirs, guard: &crate::headless::exclusions::PreparationGuard, phase: &str) {
    guard.validate(d, 1).unwrap();
    held(d, phase);
}

fn managed_payload_state(d: &QumaDirs) -> String {
    fn visit(root: &std::path::Path, current: &std::path::Path, found: &mut BTreeSet<String>) {
        for entry in std::fs::read_dir(current).unwrap() {
            let path = entry.unwrap().path();
            let metadata = std::fs::symlink_metadata(&path).unwrap();
            assert!(!metadata.file_type().is_symlink());
            if metadata.is_dir() {
                visit(root, &path, found);
            } else {
                assert!(metadata.is_file());
                found.insert(
                    path.strip_prefix(root)
                        .unwrap()
                        .to_string_lossy()
                        .into_owned(),
                );
            }
        }
    }

    let managed = d.headless_upper(1).join("EscapeFromTarkov_Data/Managed");
    let present = if managed.exists() {
        let mut found = BTreeSet::new();
        visit(&managed, &managed, &mut found);
        found.into_iter().collect::<Vec<_>>()
    } else {
        vec!["<missing managed root>".to_owned()]
    };
    let receipt_path = d.root.join("headless-policy/client-1/preparation.json");
    let receipt = std::fs::read(&receipt_path)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
        .map(|receipt| {
            let inventory = receipt["inventory"]
                .as_str()
                .unwrap_or("<missing inventory>");
            let entries = receipt["files"]
                .as_object()
                .map(|entries| entries.keys().cloned().collect::<Vec<_>>())
                .unwrap_or_default();
            format!("inventory={inventory} entries={entries:?}")
        })
        .unwrap_or_else(|| "<missing or unreadable receipt>".to_owned());
    format!("managed={present:?} receipt={receipt}")
}

pub(crate) fn assert_start(d: &QumaDirs, previous_starts: usize) {
    assert_wine(d);
    let expected = if previous_starts == 0 {
        b"".as_slice()
    } else {
        PATCHED
    };
    if previous_starts == 0 {
        assert!(!d
            .headless_upper(1)
            .join("BepInEx/config/com.fika.core.cfg")
            .exists());
    } else {
        assert_eq!(
            std::fs::read(d.headless_upper(1).join("BepInEx/config/com.fika.core.cfg")).unwrap(),
            expected
        );
    }
    assert_request_time_with_filter(d, false, Some(expected));
    let managed = d.headless_upper(1).join(MANAGED);
    let actual = std::fs::read(&managed).unwrap_or_else(|error| {
        panic!(
            "missing tracked Managed payload {} after start {}: {error}; {}",
            managed.display(),
            previous_starts + 1,
            managed_payload_state(d)
        )
    });
    assert_eq!(actual, b"mod dependency");
    for absent in [
        EXCLUDED_MANAGED,
        "EscapeFromTarkov_Data/Managed/Vanilla.dll",
        "EscapeFromTarkov_Data/Managed/nested/Nested.dll",
    ] {
        assert!(
            !d.headless_upper(1).join(absent).exists(),
            "unexpected Managed payload: {absent}"
        );
    }
    println!(
        "COLD_START phase={} udp={} payload={} receipt=v2",
        previous_starts + 1,
        if previous_starts == 0 {
            "absent"
        } else {
            "9201"
        },
        OUTPUT.len()
    );
}

fn source_ids(d: &QumaDirs) -> [(u64, u64); 3] {
    [d.spt_server.clone(), d.mod_overlay(), d.runtime_upper()].map(|p| {
        let m = std::fs::symlink_metadata(p).unwrap();
        assert!(m.is_dir() && !m.file_type().is_symlink());
        (m.dev(), m.ino())
    })
}

#[derive(Clone)]
pub(crate) struct ColdStartExpected {
    roots: [(&'static str, PathBuf, (u64, u64, u32)); 4],
    pre_setup_work: (PathBuf, (u64, u64, u32)),
    created_work: Option<(u64, u64, u32)>,
    work_binding_count: usize,
    response_id: Option<String>,
    game_bind: Option<String>,
    wine_bind: Option<String>,
}

#[derive(Clone)]
pub(crate) struct ColdDockerRecord {
    pub(crate) id: String,
    pub(crate) game_bind: String,
    pub(crate) wine_bind: String,
}

impl ColdStartExpected {
    fn directory_identity(path: &std::path::Path) -> Result<(u64, u64, u32), String> {
        let m = std::fs::symlink_metadata(path).map_err(|e| format!("{}: {e}", path.display()))?;
        if !m.is_dir() || m.file_type().is_symlink() {
            return Err(format!("{} is not a real directory", path.display()));
        }
        Ok((m.dev(), m.ino(), m.mode()))
    }

    pub(crate) fn capture(d: &QumaDirs) -> Self {
        let roots = [
            ("overlay", d.headless_overlay(1)),
            ("base", d.headless_base.clone()),
            ("upper", d.headless_upper(1)),
            ("wine-prefix", d.headless_wine_prefix(1)),
        ]
        .map(|(name, path)| {
            let identity = Self::directory_identity(&path).unwrap();
            (name, path, identity)
        });
        let work = d.headless_work(1);
        let pre_setup_work = (work.clone(), Self::directory_identity(&work).unwrap());
        Self {
            roots,
            pre_setup_work,
            created_work: None,
            work_binding_count: 0,
            response_id: None,
            game_bind: None,
            wine_bind: None,
        }
    }

    fn check_roots(&self) -> Result<(), String> {
        for (name, path, expected) in &self.roots {
            let actual = Self::directory_identity(path)
                .map_err(|e| format!("original {name} root missing: {e}"))?;
            if actual.0 != expected.0 || actual.1 != expected.1 {
                return Err(format!("original {name} backing identity changed"));
            }
        }
        Ok(())
    }

    pub(crate) fn admit_create(
        &mut self,
        d: &QumaDirs,
        line: &str,
        request: &serde_json::Value,
    ) -> Result<(), String> {
        if self.work_binding_count != 0 || self.created_work.is_some() || self.response_id.is_some()
        {
            return Err("work/create context already established".into());
        }
        if !line.starts_with("POST /containers/create?name=fika-headless-1&") {
            return Err(format!("unexpected cold create route: {line}"));
        }
        self.check_roots()?;
        if self.pre_setup_work.0 != d.headless_work(1) {
            return Err("work path changed before create".into());
        }
        let work = Self::directory_identity(&self.pre_setup_work.0)?;
        let mut entries = std::fs::read_dir(&self.pre_setup_work.0)
            .map_err(|e| format!("work directory unreadable: {e}"))?;
        if entries.next().is_some() {
            return Err("work directory not empty at create admission".into());
        }
        let binds = request["HostConfig"]["Binds"]
            .as_array()
            .ok_or("missing create binds")?;
        let game = format!(
            "{}:/opt/tarkov:O,upperdir={},workdir={}",
            d.headless_base.display(),
            d.headless_upper(1).display(),
            d.headless_work(1).display()
        );
        let wine = format!("{}:/.wine:rw,Z", d.headless_wine_prefix(1).display());
        if !binds.iter().any(|b| b.as_str() == Some(&game))
            || !binds.iter().any(|b| b.as_str() == Some(&wine))
        {
            return Err("original game/Wine create bindings not approved".into());
        }
        self.created_work = Some(work);
        self.work_binding_count += 1;
        self.game_bind = Some(game);
        self.wine_bind = Some(wine);
        Ok(())
    }

    pub(crate) fn witness(&self, case: &str, phase: &str, record: Option<&ColdDockerRecord>) {
        let (pre_dev, pre_ino, pre_mode) = self.pre_setup_work.1;
        println!("COLD_IDENTITY case={case} phase={phase} pre_setup_work_dev={pre_dev} pre_setup_work_ino={pre_ino} pre_setup_work_mode={pre_mode} create_work={:?} work_binding_count={} response_id={:?} game_bind={:?} wine_bind={:?} observed_id={:?}",
            self.created_work, self.work_binding_count, self.response_id, self.game_bind, self.wine_bind, record.map(|r| &r.id));
        for (name, path, (dev, ino, mode)) in &self.roots {
            println!("COLD_ROOT case={case} phase={phase} name={name} path={} dev={dev} ino={ino} mode={mode}", path.display());
        }
    }

    pub(crate) fn assert_after_outcome(&self, d: &QumaDirs, case: &str) {
        self.check_roots().unwrap();
        let work = Self::directory_identity(&d.headless_work(1)).unwrap();
        if self.work_binding_count == 0 {
            assert!(self.created_work.is_none() && self.response_id.is_none());
        } else {
            assert_eq!(self.work_binding_count, 1);
            assert_eq!(
                Some(work),
                self.created_work,
                "original work backing after outcome"
            );
            assert!(self.response_id.is_some());
        }
        self.witness(case, "after-outcome", None);
    }

    pub(crate) fn record_create(
        &mut self,
        _d: &QumaDirs,
        line: &str,
        request: &serde_json::Value,
        response: &str,
    ) -> ColdDockerRecord {
        assert!(line.starts_with("POST /containers/create?name=fika-headless-1&"));
        assert_eq!(
            self.work_binding_count, 1,
            "create admission must precede response"
        );
        assert!(self.response_id.is_none(), "cold create response reused");
        let id = serde_json::from_str::<serde_json::Value>(response).unwrap()["Id"]
            .as_str()
            .expect("missing successful create response ID")
            .to_owned();
        assert!(!id.is_empty());
        let binds = request["HostConfig"]["Binds"].as_array().unwrap();
        let game = self.game_bind.as_ref().unwrap();
        let wine = self.wine_bind.as_ref().unwrap();
        assert!(binds.iter().any(|b| b.as_str() == Some(game.as_str())));
        assert!(binds.iter().any(|b| b.as_str() == Some(wine.as_str())));
        self.response_id = Some(id.clone());
        ColdDockerRecord {
            id,
            game_bind: game.clone(),
            wine_bind: wine.clone(),
        }
    }

    pub(crate) fn assert_at_start(
        &self,
        d: &QumaDirs,
        line: &str,
        record: &ColdDockerRecord,
        created: bool,
        running: bool,
        starts: usize,
    ) -> Result<(), String> {
        if !created || running || starts >= 2 {
            return Err("cold start without owned stopped client".into());
        }
        if !line.starts_with("POST /containers/fika-headless-1/start ") {
            return Err(format!(
                "start route does not resolve original name: {line}"
            ));
        }
        if Some(record.id.as_str()) != self.response_id.as_deref() {
            return Err("original create response ID changed".into());
        }
        if Some(record.game_bind.as_str()) != self.game_bind.as_deref() {
            return Err("original game binding changed".into());
        }
        if Some(record.wine_bind.as_str()) != self.wine_bind.as_deref() {
            return Err("original Wine binding changed".into());
        }
        self.check_roots()?;
        if self.work_binding_count != 1 || self.created_work.is_none() {
            return Err("original work create generation absent or rebound".into());
        }
        if Some(Self::directory_identity(&self.pre_setup_work.0)?) != self.created_work {
            return Err("original work backing identity changed".into());
        }
        assert_eq!(d.headless_overlay(1), self.roots[0].1);
        Ok(())
    }
}

fn shared_snapshot(d: &QumaDirs) -> BTreeMap<PathBuf, (u32, Vec<u8>)> {
    let mut result = BTreeMap::new();
    for root in [
        d.spt_server.clone(),
        d.mod_overlay(),
        d.runtime_upper(),
        d.config_path(),
    ] {
        super::snapshot_owned_path(&d.root, &root, &mut result);
    }
    result
}

pub(crate) fn protected_without_fika(
    d: &QumaDirs,
) -> (BTreeMap<PathBuf, (u32, Vec<u8>)>, Vec<(u64, u64)>) {
    let (mut entries, ids) = super::protected_snapshot(d);
    let fika = d.headless_upper(1).join("BepInEx/config/com.fika.core.cfg");
    entries.remove(&fika.strip_prefix(&d.root).unwrap().to_path_buf());
    (entries, ids)
}

pub(crate) fn run_matrix(test_name: &'static str) {
    if std::env::var_os("QUMA_TASK2_ROOT").is_some() {
        let case = std::env::var("QUMA_TASK2_CASE").unwrap();
        let id = case.strip_prefix(PREFIX).expect("cold child prefix");
        assert!(CASES.contains(&id), "unknown cold case");
        super::super::run(test_name, &case, |f| async move { run_case(f, id).await });
        return;
    }
    let mut census = BTreeSet::new();
    for id in CASES {
        let case = format!("{PREFIX}{id}");
        super::super::run(test_name, &case, |f| async move { run_case(f, id).await });
        assert!(census.insert(id));
    }
    assert_eq!(census, CASES.into_iter().collect());
    println!("COLD_MATRIX_RECONCILED unique=6 positive=1 refusal=5");
}

async fn run_case(f: Fixture, id: &str) {
    let mut server = OwnedManifest::start_with_cold_root(Some(f.dirs.root.clone()));
    let result = std::panic::AssertUnwindSafe(async {
        let mut config = crate::config::Config::default();
        config.server_host = Some("127.0.0.1".into());
        config.server_port = Some(server.port);
        config.save(&f.dirs.config_path()).unwrap();
        seed(&f.dirs);
        for (path, bytes) in [
            (MANAGED, b"mod dependency".as_slice()),
            (EXCLUDED_MANAGED, b"excluded dependency".as_slice()),
            ("EscapeFromTarkov_Data/Managed/Vanilla.dll", b"vanilla".as_slice()),
            ("EscapeFromTarkov_Data/Managed/nested/Nested.dll", b"nested".as_slice()),
        ] {
            let source = f.dirs.mod_overlay().join(path);
            std::fs::create_dir_all(source.parent().unwrap()).unwrap();
            std::fs::write(source, bytes).unwrap();
        }
        {
            let db = f.db.lock();
            let included = db
                .insert_mod(None, None, "Managed dependency", None, "1", "local", None, None)
                .unwrap();
            let managed_bytes = b"mod dependency";
            let managed_hash = format!("{:032x}", xxhash_rust::xxh3::xxh3_128(managed_bytes));
            db.insert_file(
                included,
                MANAGED,
                Some(&managed_hash),
                Some(managed_bytes.len() as i64),
            )
            .unwrap();
            let excluded = db
                .insert_mod(None, None, "Excluded dependency", None, "1", "local", None, None)
                .unwrap();
            let group = db.insert_group("No Managed", "no-managed", "optional", true).unwrap();
            db.set_mod_group(excluded, Some(group)).unwrap();
            db.insert_file(excluded, EXCLUDED_MANAGED, None, None).unwrap();
        }
        if id == "owned-cold-managed-source-missing" {
            std::fs::remove_file(f.dirs.mod_overlay().join(MANAGED)).unwrap();
        } else if id == "owned-cold-managed-source-mismatch" {
            std::fs::write(f.dirs.mod_overlay().join(MANAGED), b"bad dependency").unwrap();
        }
        let pre_setup_wine = f.dirs.headless_overlay(1).join("wine-prefix/user.reg");
        std::fs::write(&pre_setup_wine, WINE_REGISTRY).unwrap();
        let original_wine = wine_identity(&f.dirs);
        assert_eq!(std::fs::read(&pre_setup_wine).unwrap(), WINE_REGISTRY);
        std::fs::write(
            f.dirs.root.join("cold-wine-identity.json"),
            serde_json::to_vec(&original_wine).unwrap(),
        ).unwrap();
        std::fs::write(f.dirs.root.join("cold-wine-baseline"), WINE_REGISTRY).unwrap();
        wine_witness(&f.dirs, id, "pre-setup");
        crate::client::converge::setup_client_overlay(
            &f.dirs.headless_base, &f.dirs.headless_overlay(1), 1, false,
        ).unwrap();
        assert_eq!(
            std::fs::read(&pre_setup_wine).unwrap(),
            WINE_REGISTRY,
            "COLD-01 pre-setup Wine registry was changed during setup"
        );
        assert_eq!(wine_identity(&f.dirs), original_wine, "setup replaced operator registry");
        wine_witness(&f.dirs, id, "post-setup");
        let fika = f.dirs.headless_upper(1).join("BepInEx/config/com.fika.core.cfg");
        // Only this fixture's newly seeded config is omitted; no operator input is removed.
        std::fs::remove_file(&fika).unwrap();
        assert!(!fika.exists(), "initial Fika config must be absent");
        let queue = f.dirs.root.join("queue/queued.txt");
        std::fs::create_dir_all(queue.parent().unwrap()).unwrap();
        std::fs::write(&queue, b"queued sentinel\n").unwrap();
        assert!(!f.dirs.root.join("headless-policy/client-1/preparation.json").exists());
        let roots = source_ids(&f.dirs);
        let shared = shared_snapshot(&f.dirs);
        let preserved: Vec<_> = PRESERVED.iter().skip(1).map(|(name, bytes)| {
            let p = preserved_path(&f.dirs, name);
            let m = std::fs::symlink_metadata(&p).unwrap();
            let baseline = if *name == "wine-prefix/user.reg" {
                std::fs::read(f.dirs.root.join("cold-wine-baseline")).unwrap()
            } else {
                bytes.to_vec()
            };
            assert_eq!(std::fs::read(&p).unwrap(), baseline);
            (p, m.dev(), m.ino(), m.mode(), baseline)
        }).collect();
        let config_bytes = std::fs::read(f.dirs.config_path()).unwrap();
        let guard = crate::headless::exclusions::test_support::preparation_guard(&f.dirs, 1).unwrap();
        held_original(&f.dirs, &guard, "before-create");
        if id == "owned-cold-first-manifest-invalid" {
            *server.body.lock().unwrap() = super::MISSING_SIZE;
        }
        let mut hc = crate::config::HeadlessConfig::default();
        hc.base_udp_port = 9201;
        let outcome = crate::client::converge::tests::cold_create(&f, &config, &hc, guard.clone()).await;
        held_original(&f.dirs, &guard, "after-outcome");
        wine_witness(&f.dirs, id, "child-after-outcome");
        let calls = trace(&f.dirs);
        let starts = calls.iter().filter(|s| s.contains("/start")).count();
        let stops = calls.iter().filter(|s| s.contains("/stop")).count();
        let creates = calls.iter().filter(|s| s.contains("/create?")).count();
        let removes = calls.iter().filter(|s| s.starts_with("DELETE ")).count();
        let inventory = server.served.lock().unwrap().clone();
        let expected_valid = (format!("{:x}", sha2::Sha256::digest(super::VALID.as_bytes())), super::VALID.len());
        let expected_invalid = (format!("{:x}", sha2::Sha256::digest(super::MISSING_SIZE.as_bytes())), super::MISSING_SIZE.len());
        let expected = match id {
            "owned-cold-unconfigured-two-payload-boots" => {
                (2, 1, vec![expected_valid.clone(), expected_valid.clone()])
            }
            "owned-cold-managed-source-missing" => (0, 0, vec![expected_valid.clone()]),
            "owned-cold-managed-source-mismatch" => (0, 0, vec![expected_valid.clone()]),
            "owned-cold-first-manifest-invalid" => (0, 0, vec![expected_invalid.clone()]),
            "owned-cold-second-manifest-invalid" => {
                (1, 1, vec![expected_valid.clone(), expected_invalid.clone()])
            }
            "owned-cold-between-boots-invalid-policy" => (1, 1, vec![expected_valid.clone()]),
            _ => unreachable!(),
        };
        let expected_removes = usize::from(matches!(id,
            "owned-cold-managed-source-missing"
                | "owned-cold-managed-source-mismatch"
                | "owned-cold-first-manifest-invalid"
        ));
        let outcome_error = outcome.as_ref().err().map(|e| format!("{e:#}"));
        assert_eq!(
            (creates, starts, stops, removes),
            (1, expected.0, expected.1, expected_removes),
            "cold lifecycle trace: {calls:?}; outcome_error={outcome_error:?}"
        );
        if expected_removes == 1 {
            assert_eq!(
                calls.iter().filter(|s| s.starts_with("DELETE ")).map(String::as_str).collect::<Vec<_>>(),
                vec!["DELETE /containers/owned-id?v=false&force=false&link=false HTTP/1.1"],
                "cold rollback must remove only the original ID with safe flags"
            );
        }
        assert_eq!(inventory, expected.2, "cold manifest phases");
        assert_eq!(server.requests.load(Ordering::SeqCst), inventory.len());
        assert_eq!(source_ids(&f.dirs), roots, "shared publication root replaced");
        assert_eq!(shared_snapshot(&f.dirs), shared, "shared publication bytes/modes/membership changed");
        for (p, dev, ino, mode, bytes) in preserved {
            let m = std::fs::symlink_metadata(&p).unwrap();
            assert_eq!((m.dev(), m.ino(), m.mode()), (dev, ino, mode), "preserved identity {p:?}");
            assert_eq!(std::fs::read(&p).unwrap(), bytes, "preserved bytes {p:?}");
        }
        assert_eq!(std::fs::read(f.dirs.config_path()).unwrap(), config_bytes);
        assert_eq!(std::fs::read(queue).unwrap(), b"queued sentinel\n");
        let error = if id == "owned-cold-unconfigured-two-payload-boots" {
            outcome.unwrap_or_else(|e| panic!("cold final start refused: {e:#}"));
            assert_start(&f.dirs, 1);
            String::new()
        } else {
            let e = format!("{:#}", outcome.expect_err("cold refusal unexpectedly started"));
            let fragment = if id == "owned-cold-between-boots-invalid-policy" {
                "mod_groups"
            } else if id == "owned-cold-managed-source-missing" {
                "missing published source"
            } else if id == "owned-cold-managed-source-mismatch" {
                "recorded hash/size verification"
            } else {
                "invalid SPT bundle manifest"
            };
            assert!(e.contains(fragment), "wrong cold refusal: {e}");
            if expected_removes == 1 {
                assert!(!e.contains("rollback failure"), "cold rollback failed: {e}");
            }
            if starts == 0 {
                assert!(!fika.exists());
                assert!(!f.dirs.root.join("headless-policy/client-1/preparation.json").exists());
            } else {
                assert_eq!(std::fs::read(&fika).unwrap(), PATCHED, "managed UDP patch absent after first stop");
                assert_request_time_with_filter(&f.dirs, false, Some(PATCHED));
            }
            println!("COLD_ERROR id={id} phase={} error={e}", if starts == 0 { "first-manifest" } else if id.ends_with("invalid-policy") { "second-policy" } else { "second-manifest" });
            e
        };
        held_original(&f.dirs, &guard, "before-release");
        println!("COLD_WITNESS id={id} absent_before=true generated_first={} patched_after={} starts={starts} stops={stops} creates={creates} removes={removes} inventory_requests={} roots={roots:?} receipt={} error={error:?} trace={calls:?} served={inventory:?}",
            starts > 0, starts > 0, inventory.len(), starts > 0);
    }).catch_unwind().await;
    let join = server.stop_join();
    let closed = std::net::TcpStream::connect(("127.0.0.1", server.port)).is_err();
    println!(
        "COLD_HTTPS_CLEANUP id={id} joined={} closed={closed}",
        join.is_ok()
    );
    assert!(join.is_ok() && closed, "cold HTTPS cleanup failed");
    if let Err(panic) = result {
        std::panic::resume_unwind(panic);
    }
}

pub(crate) fn assert_child(case: &str, output: &str, calls: &[String]) {
    let id = case.strip_prefix(PREFIX).unwrap();
    assert!(CASES.contains(&id));
    assert_eq!(output.matches(&format!("COLD_WITNESS id={id} ")).count(), 1);
    assert!(output.contains(&format!(
        "COLD_HTTPS_CLEANUP id={id} joined=true closed=true"
    )));
    let starts = calls.iter().filter(|s| s.contains("/start")).count();
    let stops = calls.iter().filter(|s| s.contains("/stop")).count();
    let expected = match id {
        "owned-cold-unconfigured-two-payload-boots" => (2, 1, 2),
        "owned-cold-managed-source-missing" => (0, 0, 1),
        "owned-cold-managed-source-mismatch" => (0, 0, 1),
        "owned-cold-first-manifest-invalid" => (0, 0, 1),
        "owned-cold-second-manifest-invalid" => (1, 1, 2),
        "owned-cold-between-boots-invalid-policy" => (1, 1, 1),
        _ => unreachable!(),
    };
    let expected_removes = usize::from(matches!(
        id,
        "owned-cold-managed-source-missing"
            | "owned-cold-managed-source-mismatch"
            | "owned-cold-first-manifest-invalid"
    ));
    assert_eq!((starts, stops), (expected.0, expected.1));
    let deletes: Vec<_> = calls
        .iter()
        .filter(|s| s.starts_with("DELETE "))
        .map(String::as_str)
        .collect();
    assert_eq!(deletes.len(), expected_removes);
    if expected_removes == 1 {
        assert_eq!(
            deletes,
            vec!["DELETE /containers/owned-id?v=false&force=false&link=false HTTP/1.1"]
        );
        let fragment = match id {
            "owned-cold-managed-source-missing" => "missing published source",
            "owned-cold-managed-source-mismatch" => "recorded hash/size verification",
            "owned-cold-first-manifest-invalid" => "invalid SPT bundle manifest",
            _ => unreachable!(),
        };
        assert!(
            output.contains(fragment),
            "missing original preparation error: {output}"
        );
        assert!(
            !output.contains("rollback failure"),
            "cold rollback failed: {output}"
        );
    }
    // The Docker handler logs request-time starts in the parent, not child stdout.
    assert_eq!(
        output.matches("COLD_START phase=").count(),
        usize::from(starts == 2)
    );
    assert_eq!(
        output.matches("COLD_GUARD phase=inventory-request").count(),
        expected.2
    );
    assert_eq!(calls.iter().filter(|s| s.contains("/create?")).count(), 1);
    assert!(
        calls.iter().all(|s| s.contains("/create?")
            || s.contains("/json")
            || s.contains("/start")
            || s.contains("/stop")
            || (expected_removes == 1
                && s == "DELETE /containers/owned-id?v=false&force=false&link=false HTTP/1.1")),
        "unexpected cold Docker request {calls:?}"
    );
    println!(
        "COLD_CHILD_COMPLETE id={id} starts={starts} stops={stops} inventory={} trace={calls:?}",
        expected.2
    );
}

#[test]
fn cold_start_binding_oracle_sensitivity() {
    const START: &str = "POST /containers/fika-headless-1/start HTTP/1.1";
    fn fixture() -> (
        tempfile::TempDir,
        QumaDirs,
        ColdStartExpected,
        ColdDockerRecord,
    ) {
        let temp = tempfile::tempdir().unwrap();
        let d = QumaDirs::from_root(temp.path().to_owned());
        for path in [
            d.headless_base.clone(),
            d.headless_upper(1),
            d.headless_work(1),
            d.headless_wine_prefix(1),
        ] {
            std::fs::create_dir_all(&path).unwrap();
            if path != d.headless_work(1) {
                std::fs::write(path.join("shape-marker"), b"unchanged owned bytes\n").unwrap();
            }
        }
        let mut expected = ColdStartExpected::capture(&d);
        let game = format!(
            "{}:/opt/tarkov:O,upperdir={},workdir={}",
            d.headless_base.display(),
            d.headless_upper(1).display(),
            d.headless_work(1).display()
        );
        let wine = format!("{}:/.wine:rw,Z", d.headless_wine_prefix(1).display());
        let request = serde_json::json!({"HostConfig":{"Binds":[game,wine]}});
        expected
            .admit_create(
                &d,
                "POST /containers/create?name=fika-headless-1&platform= HTTP/1.1",
                &request,
            )
            .unwrap();
        let record = expected.record_create(
            &d,
            "POST /containers/create?name=fika-headless-1&platform= HTTP/1.1",
            &request,
            "{\"Id\":\"owned-id\",\"Warnings\":[]}",
        );
        assert_eq!(expected.work_binding_count, 1);
        let refused = expected
            .admit_create(
                &d,
                "POST /containers/create?name=fika-headless-1&platform= HTTP/1.1",
                &request,
            )
            .unwrap_err();
        assert!(refused.contains("already established"));
        println!("COLD_SENSITIVITY axis=second-admission detected=true work_binding_count={} error={refused}", expected.work_binding_count);
        (temp, d, expected, record)
    }
    fn shape(root: &std::path::Path) -> BTreeMap<PathBuf, (u32, Vec<u8>)> {
        fn visit(
            root: &std::path::Path,
            path: &std::path::Path,
            out: &mut BTreeMap<PathBuf, (u32, Vec<u8>)>,
        ) {
            let meta = std::fs::symlink_metadata(path).unwrap();
            assert!(!meta.file_type().is_symlink());
            out.insert(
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
                    visit(root, &entry.unwrap().path(), out);
                }
            }
        }
        let mut out = BTreeMap::new();
        visit(root, root, &mut out);
        out
    }
    fn copy_shape(from: &std::path::Path, to: &std::path::Path) {
        let meta = std::fs::symlink_metadata(from).unwrap();
        assert!(!meta.file_type().is_symlink());
        if meta.is_dir() {
            std::fs::create_dir(to).unwrap();
            for entry in std::fs::read_dir(from).unwrap() {
                let entry = entry.unwrap();
                copy_shape(&entry.path(), &to.join(entry.file_name()));
            }
        } else {
            assert!(meta.is_file());
            std::fs::copy(from, to).unwrap();
        }
        std::fs::set_permissions(to, meta.permissions()).unwrap();
    }
    let (temp, d, expected, record) = fixture();
    for phase in 0..2 {
        assert!(expected
            .assert_at_start(&d, START, &record, true, false, phase)
            .is_ok());
        println!(
            "COLD_SENSITIVITY phase={} axis=positive accepted=true",
            phase + 1
        );
        for (axis, change) in ["id", "game", "wine"].into_iter().enumerate() {
            let mut changed = record.clone();
            match axis {
                0 => changed.id.push_str("-wrong"),
                1 => changed.game_bind.push_str("-wrong"),
                2 => changed.wine_bind.push_str("-wrong"),
                _ => unreachable!(),
            }
            let error = expected
                .assert_at_start(&d, START, &changed, true, false, phase)
                .unwrap_err();
            assert!(
                error.to_lowercase().contains(change),
                "{change} not isolated: {error}"
            );
            println!(
                "COLD_SENSITIVITY phase={} axis={change} detected=true error={error}",
                phase + 1
            );
        }
    }
    temp.close().unwrap();
    for (axis, pick) in ["overlay", "base", "upper", "work", "wine-prefix"]
        .into_iter()
        .enumerate()
    {
        for phase in 0..2 {
            let (temp, d, expected, record) = fixture();
            let root = if pick == "work" {
                expected.pre_setup_work.0.clone()
            } else {
                expected.roots[if axis == 4 { 3 } else { axis }].1.clone()
            };
            let before = shape(&root);
            let retained = d.root.join(format!("retained-{pick}-{phase}"));
            std::fs::rename(&root, &retained).unwrap();
            copy_shape(&retained, &root);
            let original = std::fs::symlink_metadata(&retained).unwrap();
            let replacement = std::fs::symlink_metadata(&root).unwrap();
            assert_ne!(
                (original.dev(), original.ino()),
                (replacement.dev(), replacement.ino())
            );
            assert_eq!(shape(&retained), before);
            assert_eq!(shape(&root), before);
            let mut no_rebind = expected.clone();
            let game = record.game_bind.clone();
            let wine = record.wine_bind.clone();
            let request = serde_json::json!({"HostConfig":{"Binds":[game,wine]}});
            assert!(no_rebind
                .admit_create(
                    &d,
                    "POST /containers/create?name=fika-headless-1&platform= HTTP/1.1",
                    &request
                )
                .is_err());
            assert_eq!(no_rebind.created_work, expected.created_work);
            let error = expected
                .assert_at_start(&d, START, &record, true, false, phase)
                .unwrap_err();
            assert!(error.contains(pick), "{pick} not isolated: {error}");
            assert!(retained.is_dir());
            println!("COLD_SENSITIVITY phase={} axis={pick} original_retained=true identical_shape=true detected=true error={error}", phase + 1);
            temp.close().unwrap();
            assert!(!root.exists() && !retained.exists());
        }
    }
}
