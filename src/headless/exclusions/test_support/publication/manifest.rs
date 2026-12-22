//! Raw, independently pinned manifest bodies at the complete/no-op start boundary.
use super::{assert_request_time, protected_snapshot, seed, trace, OwnedManifest, VALID};
use crate::headless::exclusions::{lifecycle, PolicySnapshot};
use futures_util::FutureExt;
use sha2::Digest;
use std::{collections::BTreeSet, sync::atomic::Ordering};

// Counterfactuals: returning a cached complete receipt before refetching the
// whole typed manifest; collapsing duplicate raw keys through a JSON map;
// reducing duplicate destinations/sources before semantic validation; admitting
// a valid first row while later rows are invalid. All must fail on the second
// ordinary start, without writing the previously complete private state.
#[derive(Clone, Copy)]
pub(crate) struct CaseSpec {
    pub(crate) id: &'static str,
    pub(super) body: &'static str,
    pub(crate) sha256: &'static str,
    pub(crate) size: usize,
    pub(crate) stage: &'static str,
    pub(super) context: &'static str,
}

const CASES: [CaseSpec; 35] = [
    CaseSpec { id: "valid-control", body: "[{\"Crc\":3548996088,\"FileName\":\"layer.bundle\",\"ModPath\":\"user/mods/LayerProbe\",\"Size\":15}]", sha256: "75816a429916f4ee70733a95b3d1e5d037d85ec46e07556795d8a598fc172d23", size: 89, stage: "control", context: "" },
    CaseSpec { id: "missing-modpath", body: "[{\"Crc\":3548996088,\"FileName\":\"layer.bundle\",\"Size\":15}]", sha256: "6971fa1db5bc18c9fc6351bf79aac7972d35d1ef33cee9951ea8717f576667b4", size: 56, stage: "typed_decode", context: "invalid SPT bundle manifest" },
    CaseSpec { id: "modpath-null", body: "[{\"Crc\":3548996088,\"FileName\":\"layer.bundle\",\"ModPath\":null,\"Size\":15}]", sha256: "2d467ffb5ae52b8037f69908f281dacc614de7dd16a4cb3354802e66f5582b4a", size: 71, stage: "typed_decode", context: "invalid SPT bundle manifest" },
    CaseSpec { id: "modpath-wrong-type", body: "[{\"Crc\":3548996088,\"FileName\":\"layer.bundle\",\"ModPath\":123,\"Size\":15}]", sha256: "e58d88742d504cab771be505b9180ed9024ba80c6d5cbad9b4e0065c5cd70295", size: 70, stage: "typed_decode", context: "invalid SPT bundle manifest" },
    CaseSpec { id: "missing-filename", body: "[{\"Crc\":3548996088,\"ModPath\":\"user/mods/LayerProbe\",\"Size\":15}]", sha256: "be01bd0da4116753fc54fc513f20569ae4e3b891b72716e7ea4747e0f2117d8d", size: 63, stage: "typed_decode", context: "invalid SPT bundle manifest" },
    CaseSpec { id: "filename-null", body: "[{\"Crc\":3548996088,\"FileName\":null,\"ModPath\":\"user/mods/LayerProbe\",\"Size\":15}]", sha256: "f00219da432db66de097400bf69cf15130004facb87eff31587b976f07a2219d", size: 79, stage: "typed_decode", context: "invalid SPT bundle manifest" },
    CaseSpec { id: "filename-wrong-type", body: "[{\"Crc\":3548996088,\"FileName\":123,\"ModPath\":\"user/mods/LayerProbe\",\"Size\":15}]", sha256: "9615c4e691de070bcb017cddab3ccc34d93734265eb7fd92b2c333ef5b898210", size: 78, stage: "typed_decode", context: "invalid SPT bundle manifest" },
    CaseSpec { id: "missing-crc", body: "[{\"FileName\":\"layer.bundle\",\"ModPath\":\"user/mods/LayerProbe\",\"Size\":15}]", sha256: "fb78fead940626c102ca24e9bdef53e76effbc7cc0e422423519445825260f59", size: 72, stage: "typed_decode", context: "invalid SPT bundle manifest" },
    CaseSpec { id: "crc-null", body: "[{\"Crc\":null,\"FileName\":\"layer.bundle\",\"ModPath\":\"user/mods/LayerProbe\",\"Size\":15}]", sha256: "01b9c9c69427b2c7a96cb05a7fd392935446c26d28ad4903679399158ff5a65f", size: 83, stage: "typed_decode", context: "invalid SPT bundle manifest" },
    CaseSpec { id: "crc-wrong-type", body: "[{\"Crc\":\"15\",\"FileName\":\"layer.bundle\",\"ModPath\":\"user/mods/LayerProbe\",\"Size\":15}]", sha256: "926ace7c43643a84aa1358e3ef415d07087bb78dca2b08b292389be81d6e0f75", size: 83, stage: "typed_decode", context: "invalid SPT bundle manifest" },
    CaseSpec { id: "missing-size", body: "[{\"Crc\":3548996088,\"FileName\":\"layer.bundle\",\"ModPath\":\"user/mods/LayerProbe\"}]", sha256: "6edd11be549992630c7854c4c2958bb21775529af0e9899bd824c8d42105c6e7", size: 79, stage: "typed_decode", context: "invalid SPT bundle manifest" },
    CaseSpec { id: "size-null", body: "[{\"Crc\":3548996088,\"FileName\":\"layer.bundle\",\"ModPath\":\"user/mods/LayerProbe\",\"Size\":null}]", sha256: "bc0084e4de8018eb9e65a77e20161ffed37e0268c834c3cbb1378b9cd842488c", size: 91, stage: "typed_decode", context: "invalid SPT bundle manifest" },
    CaseSpec { id: "size-wrong-type", body: "[{\"Crc\":3548996088,\"FileName\":\"layer.bundle\",\"ModPath\":\"user/mods/LayerProbe\",\"Size\":\"15\"}]", sha256: "bd2def7c2a12ff77c38d887639befcef4eaa434cc7a80bcfa2d05a866027cbcb", size: 91, stage: "typed_decode", context: "invalid SPT bundle manifest" },
    CaseSpec { id: "crc-negative", body: "[{\"Crc\":-1,\"FileName\":\"layer.bundle\",\"ModPath\":\"user/mods/LayerProbe\",\"Size\":15}]", sha256: "faf7e99878cbde94261657e0dbf2d4cf687cd2bce31997212b30c69489fea6c1", size: 81, stage: "typed_decode", context: "invalid SPT bundle manifest" },
    CaseSpec { id: "crc-u32-overflow", body: "[{\"Crc\":4294967296,\"FileName\":\"layer.bundle\",\"ModPath\":\"user/mods/LayerProbe\",\"Size\":15}]", sha256: "056d09cce3413a8e5a34aa30412fcdf3bd45cc6e91f1180b10cf588234152c06", size: 89, stage: "typed_decode", context: "invalid SPT bundle manifest" },
    CaseSpec { id: "size-negative", body: "[{\"Crc\":3548996088,\"FileName\":\"layer.bundle\",\"ModPath\":\"user/mods/LayerProbe\",\"Size\":-1}]", sha256: "8282c1f3295eb320a9c01f30b29dedb2c1e55a3ddc8465f56e025298ba819173", size: 89, stage: "typed_decode", context: "invalid SPT bundle manifest" },
    CaseSpec { id: "size-u64-overflow", body: "[{\"Crc\":3548996088,\"FileName\":\"layer.bundle\",\"ModPath\":\"user/mods/LayerProbe\",\"Size\":18446744073709551616}]", sha256: "ffbbc7e7542774f82b881c12ca9965797bc2acd034cde960d8a6a9bcbab910ce", size: 107, stage: "typed_decode", context: "invalid SPT bundle manifest" },
    CaseSpec { id: "absolute-source", body: "[{\"Crc\":3548996088,\"FileName\":\"layer.bundle\",\"ModPath\":\"/user/mods/LayerProbe\",\"Size\":15}]", sha256: "b609abbac3ff43aac2974fcd3757bee42824c1f0de370a6549f0fe98607abed4", size: 90, stage: "inventory_semantics", context: "unsafe relative filesystem path" },
    CaseSpec { id: "source-parent-traversal", body: "[{\"Crc\":3548996088,\"FileName\":\"layer.bundle\",\"ModPath\":\"user/mods/../LayerProbe\",\"Size\":15}]", sha256: "a71057c8e7787316ff95437ff31a2d9b2a492b634a22fcd99c98735c11b73188", size: 92, stage: "inventory_semantics", context: "unsafe relative filesystem path" },
    CaseSpec { id: "source-wrong-root", body: "[{\"Crc\":3548996088,\"FileName\":\"layer.bundle\",\"ModPath\":\"user/cache/LayerProbe\",\"Size\":15}]", sha256: "035baaeb24874951f814a92fe7b8e61ed9b2e312ceae4952061c586bc37a4190", size: 90, stage: "inventory_semantics", context: "unsafe or inconsistent SPT bundle path" },
    CaseSpec { id: "filename-with-parent", body: "[{\"Crc\":3548996088,\"FileName\":\"../layer.bundle\",\"ModPath\":\"user/mods/LayerProbe\",\"Size\":15}]", sha256: "4c8a9cc6c19140429bae61d67bb2bd6981115208e88164b3c0e57b5d286da107", size: 92, stage: "inventory_semantics", context: "unsafe relative filesystem path" },
    CaseSpec { id: "filename-noncanonical", body: "[{\"Crc\":3548996088,\"FileName\":\"nested//layer.bundle\",\"ModPath\":\"user/mods/LayerProbe\",\"Size\":15}]", sha256: "8723ebce1a669c4966d2d3cd9fb9b3e9afb9c51478a641cd56fbb4c4b0f544f2", size: 97, stage: "inventory_semantics", context: "noncanonical published path" },
    CaseSpec { id: "modpath-is-not-directory", body: "[{\"Crc\":3548996088,\"FileName\":\"other.bundle\",\"ModPath\":\"user/mods/LayerProbe/bundles\",\"Size\":15}]", sha256: "d37f9dc5dbc30deb530e51e7013bbbd2ae2e44a7a7a0a8ff2c673a4a8f127e5a", size: 97, stage: "inventory_semantics", context: "unsafe or inconsistent SPT bundle path" },
    CaseSpec { id: "crc-mismatch", body: "[{\"Crc\":3548996089,\"FileName\":\"layer.bundle\",\"ModPath\":\"user/mods/LayerProbe\",\"Size\":15}]", sha256: "cba49096acea733dd3a94fc9e1b858aa5e43bd08acaff874932b358c54f1d90f", size: 89, stage: "source_verification", context: "bundle CRC/size mismatch" },
    CaseSpec { id: "size-mismatch", body: "[{\"Crc\":3548996088,\"FileName\":\"layer.bundle\",\"ModPath\":\"user/mods/LayerProbe\",\"Size\":16}]", sha256: "ddca69e5bff81ccfc51486b30928dafdfc8a33174660193942cc2dc7a07bebd7", size: 89, stage: "source_verification", context: "bundle CRC/size mismatch" },
    CaseSpec { id: "missing-source", body: "[{\"Crc\":3548996088,\"FileName\":\"layer.bundle\",\"ModPath\":\"user/mods/Absent\",\"Size\":15}]", sha256: "472ba3b6ea7751e866b4d262d89d340673fb81c23c001875b752abe9a953c3b0", size: 85, stage: "source_verification", context: "missing published source" },
    CaseSpec { id: "duplicate-effective-identity", body: "[{\"Crc\":3548996088,\"FileName\":\"layer.bundle\",\"ModPath\":\"user/mods/LayerProbe\",\"Size\":15},{\"Crc\":3548996088,\"FileName\":\"layer.bundle\",\"ModPath\":\"user/mods/LayerProbe\",\"Size\":15}]", sha256: "64fac38304b2ee47c0b6a2be0445c0d52e0664a88c7389af0bd05c0ab27b7585", size: 177, stage: "inventory_semantics", context: "duplicate or conflicting bundle inventory" },
    CaseSpec { id: "conflicting-destination", body: "[{\"Crc\":3548996088,\"FileName\":\"layer.bundle\",\"ModPath\":\"user/mods/LayerProbe\",\"Size\":15},{\"Crc\":3548996088,\"FileName\":\"layer.bundle\",\"ModPath\":\"user/mods/Other\",\"Size\":15}]", sha256: "9b1c22c0f323857e70a0fb2f843e10a8ad5e6257cbd46245bb59a3e0c52d5458", size: 172, stage: "inventory_semantics", context: "duplicate or conflicting bundle inventory" },
    CaseSpec { id: "duplicate-source-different-destination", body: "[{\"Crc\":3548996088,\"FileName\":\"layer.bundle\",\"ModPath\":\"user/mods/LayerProbe\",\"Size\":15},{\"Crc\":3548996089,\"FileName\":\"layer.bundle\",\"ModPath\":\"user/mods/LayerProbe\",\"Size\":15}]", sha256: "728ac07ca9c1ab25012fdf4e9a5ac2f4fefcd47be661a4f853723b30f4f7b7b4", size: 177, stage: "inventory_semantics", context: "duplicate or conflicting bundle inventory" },
    CaseSpec { id: "malformed-truncated", body: "[{\"Crc\":3548996088,\"FileName\":\"layer.bundle\",\"ModPath\":\"user/mods/LayerProbe\",\"Size\":15}", sha256: "7f942e8670621f4f945eb59ce9cd77d6a24ab5ffbc7a42f8e83911ee5fec8aa2", size: 88, stage: "typed_decode", context: "invalid SPT bundle manifest" },
    CaseSpec { id: "malformed-trailing-data", body: "[{\"Crc\":3548996088,\"FileName\":\"layer.bundle\",\"ModPath\":\"user/mods/LayerProbe\",\"Size\":15}] trailing", sha256: "ade262e54b2f6af29dc62911836a4e127cf6c0d88312bcee3b661e02a7b23aaa", size: 98, stage: "typed_decode", context: "invalid SPT bundle manifest" },
    CaseSpec { id: "root-object-not-array", body: "{\"Crc\":3548996088,\"FileName\":\"layer.bundle\",\"ModPath\":\"user/mods/LayerProbe\",\"Size\":15}", sha256: "7337e81a84e743a0aeff862894acf8a827628883538fe703dccc62990e64cfe8", size: 87, stage: "typed_decode", context: "invalid SPT bundle manifest" },
    CaseSpec { id: "late-missing-size-after-valid", body: "[{\"Crc\":3548996088,\"FileName\":\"layer.bundle\",\"ModPath\":\"user/mods/LayerProbe\",\"Size\":15},{\"Crc\":3548996088,\"FileName\":\"layer.bundle\",\"ModPath\":\"user/mods/LayerProbe\"}]", sha256: "f53a6c450da5edc536fb69dc219fd451d41f28f6bdfe9625f6182c3f7b02af4b", size: 167, stage: "typed_decode", context: "invalid SPT bundle manifest" },
    CaseSpec { id: "duplicate-size-key", body: "[{\"Crc\":3548996088,\"FileName\":\"layer.bundle\",\"ModPath\":\"user/mods/LayerProbe\",\"Size\":15,\"Size\":15}]", sha256: "11cc78814c657d03a3cd388b454e4c1da0762b20a2fc88afb6a6fe88628ddd18", size: 99, stage: "typed_decode", context: "invalid SPT bundle manifest" },
    CaseSpec { id: "unused-metadata-positive", body: "[{\"Crc\":3548996088,\"FileName\":\"layer.bundle\",\"ModPath\":\"user/mods/LayerProbe\",\"Size\":15,\"UnusedMetadata\":{\"description\":\"ignored upstream metadata\"}}]", sha256: "b21b3e38ac385ac99fe16d8e0e9a43706ec5ba59e0cbe76cbda46985ac508968", size: 150, stage: "control", context: "" },
];

pub(super) fn cases() -> &'static [CaseSpec; 35] {
    &CASES
}

pub(crate) fn expected(id: &str) -> Option<CaseSpec> {
    id.strip_prefix("diagnostic-publication-manifest-")
        .and_then(|id| CASES.iter().find(|case| case.id == id).copied())
}

pub(crate) fn assert_trace(case: CaseSpec, lines: &[String]) {
    let allowed = [
        "GET /containers/fika-headless-1/json HTTP/1.1",
        "POST /containers/fika-headless-1/start HTTP/1.1",
        "POST /containers/fika-headless-1/stop?t=1 HTTP/1.1",
    ];
    assert!(
        lines.iter().all(|s| allowed.contains(&s.as_str())),
        "forbidden lifecycle call: {lines:?}"
    );
    let starts = lines.iter().filter(|s| s.contains("/start")).count();
    let stops = lines.iter().filter(|s| s.contains("/stop")).count();
    assert_eq!(
        starts,
        if case.stage == "control" { 2 } else { 1 },
        "case={} trace={lines:?}",
        case.id
    );
    assert_eq!(stops, 1, "case={} trace={lines:?}", case.id);
    let first = lines.iter().position(|s| s.contains("/start")).unwrap();
    let stop = lines.iter().position(|s| s.contains("/stop")).unwrap();
    assert!(first < stop);
    if starts == 2 {
        assert!(stop < lines.iter().rposition(|s| s.contains("/start")).unwrap());
    }
}

pub(crate) fn run_manifest_matrix(test_name: &'static str) {
    if std::env::var_os("QUMA_TASK2_ROOT").is_some() {
        let selected = std::env::var("QUMA_TASK2_CASE").expect("child case identity");
        let case = expected(&selected).expect("child selected an unknown manifest ID");
        super::super::run(
            test_name,
            &selected,
            |f| async move { run_case(f, case).await },
        );
        return;
    }
    let mut completed = BTreeSet::new();
    for case in CASES {
        assert_eq!(case.body.len(), case.size, "{} transcribed size", case.id);
        assert_eq!(
            format!("{:x}", sha2::Sha256::digest(case.body.as_bytes())),
            case.sha256,
            "{} transcribed hash",
            case.id
        );
        let name = format!("diagnostic-publication-manifest-{}", case.id);
        super::super::run(test_name, &name, |f| async move { run_case(f, case).await });
        assert!(completed.insert(case.id), "duplicate execution {}", case.id);
        println!(
            "MATRIX_COMPLETE id={} sha256={} size={} stage={}",
            case.id, case.sha256, case.size, case.stage
        );
    }
    assert_eq!(completed.len(), 35);
    assert_eq!(completed, CASES.iter().map(|c| c.id).collect());
    println!(
        "MATRIX_RECONCILED actual_unique={} controls=2 refusals=33",
        completed.len()
    );
}

pub(super) struct B1Publication {
    _root: tempfile::TempDir,
    pub(super) dirs: crate::dirs::QumaDirs,
    pub(super) db: std::sync::Arc<parking_lot::Mutex<crate::db::Database>>,
    pub(super) https: OwnedManifest,
    _docker: wiremock::MockServer,
    manager: crate::container::ContainerManager,
    spt: crate::spt::server::SptClient,
}

impl B1Publication {
    pub(super) async fn new(runtime: &str) -> Self {
        use std::sync::{atomic::AtomicBool, Arc};
        use wiremock::{
            matchers::{method, path_regex},
            Mock, MockServer, ResponseTemplate,
        };
        let root = tempfile::tempdir().unwrap();
        let dirs = crate::dirs::QumaDirs::from_root(root.path().to_owned());
        let runtime_dir = dirs.spt_server.join(runtime);
        std::fs::create_dir_all(runtime_dir.join("SPT_Data/configs")).unwrap();
        std::fs::write(
            runtime_dir.join("SPT_Data/configs/core.json"),
            r#"{"compatibleTarkovVersion":"0.16.9-40743"}"#,
        )
        .unwrap();
        std::fs::write(
            runtime_dir.join("SPT.Server.deps.json"),
            r#"{"libraries":{"SPT.Server/4.1.6-RELEASE":{}}}"#,
        )
        .unwrap();
        let db = Arc::new(parking_lot::Mutex::new(
            crate::db::Database::open_in_memory().unwrap(),
        ));
        let https = OwnedManifest::start_for_supervisor(
            Arc::new(AtomicBool::new(true)),
            Arc::new(AtomicBool::new(true)),
        );
        https.set_body("[]");
        let docker = MockServer::start().await;
        Mock::given(method("GET")).and(path_regex(r"/containers/configured-server/json$"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"Id":"a".repeat(64),"Config":{"Labels":{"managed-by":"quma"}},"State":{"Status":"running","Running":true,"Paused":false,"Restarting":false,"StartedAt":"2026-12-13T10:00:00Z"},"HostConfig":{"Binds":[format!("{}:/opt/server:rw,Z",dirs.spt_runtime().display())]},"Mounts":[]})))
            .mount(&docker).await;
        let manager = crate::container::ContainerManager::with_test_connection(
            bollard::Docker::connect_with_http(&docker.uri(), 10, bollard::API_DEFAULT_VERSION)
                .unwrap(),
            Arc::default(),
            Arc::default(),
        );
        let spt = crate::spt::server::SptClient::new("127.0.0.1", https.port).unwrap();
        Self {
            _root: root,
            dirs,
            db,
            https,
            _docker: docker,
            manager,
            spt,
        }
    }

    pub(super) fn facts(&self) -> crate::headless::provisioning::inventory::Facts {
        crate::headless::provisioning::inventory::Facts::load(&self.db.lock()).unwrap()
    }

    pub(super) fn source(&self) -> crate::headless::provisioning::inventory::Source<'_> {
        crate::headless::provisioning::inventory::Source {
            dirs: &self.dirs,
            db: &self.db,
            spt: &self.spt,
            server_container: Some("configured-server"),
            manager: &self.manager,
            observation_counter: None,
        }
    }

    pub(super) fn write(&self, name: &str, bytes: &[u8]) {
        let target = self.dirs.spt_server.join(name);
        std::fs::create_dir_all(target.parent().unwrap()).unwrap();
        std::fs::write(target, bytes).unwrap();
    }

    pub(super) fn snapshot(
        &self,
    ) -> std::collections::BTreeMap<std::path::PathBuf, (u32, Vec<u8>)> {
        let mut out = std::collections::BTreeMap::new();
        super::snapshot(&self.dirs.root, &self.dirs.root, &mut out);
        out
    }

    fn fresh(&self, runtime: &str) {
        for key in ["nested/A.bundle", "nested/B.bundle"] {
            self.write(&format!("{runtime}/user/mods/Fresh/bundles/{key}"), b"abc");
        }
        self.write(
            &format!("{runtime}/user/mods/Fresh/bundles.json"),
            br#"{"manifest":[{"key":"nested/A.bundle"},{"key":"nested/B.bundle"}]}"#,
        );
        self.write("BepInEx/plugins/Unrelated.dll", b"plugin");
    }
}

impl Drop for B1Publication {
    fn drop(&mut self) {
        self.https.stop_join().unwrap();
    }
}

// The marker is installation-scoped and opt-in; ordinary tests never create it.
// A bounded filesystem handshake holds the second bulk scan while an actor changes evidence.
pub(crate) fn b1_revalidation_barrier(root: &std::path::Path) {
    if !root.join("b1-hold-revalidation").exists() {
        return;
    }
    std::fs::write(root.join("b1-revalidation-held"), b"").unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while !root.join("b1-release-revalidation").exists() {
        assert!(
            std::time::Instant::now() < deadline,
            "revalidation actor did not release barrier"
        );
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
}

#[tokio::test]
async fn b1_certification_capture_refuses_dirty_source_before_observation() {
    let f = B1Publication::new("SPT_Runtime").await;
    f.db.lock().conn().execute(
        "UPDATE headless_publication SET active_id = 'dirty-capture', active_kind = 'source' WHERE id = 1",
        [],
    ).unwrap();
    let transition = std::sync::Arc::new(
        crate::server_transition::TransitionGuard::try_acquire(&f.dirs).unwrap(),
    );
    let before = f.snapshot();
    let source_opens = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let mut source = f.source();
    source.observation_counter = Some(source_opens.clone());
    let error = crate::headless::publication::capture(&source, &transition)
        .await
        .err()
        .expect("dirty source must refuse certification");
    assert!(error
        .to_string()
        .contains("orphaned active publication state"));
    assert_eq!(f.snapshot(), before);
    assert_eq!(
        f.https.requests.load(Ordering::SeqCst),
        0,
        "dirty source reached HTTP"
    );
    assert_eq!(
        source_opens.load(Ordering::SeqCst),
        0,
        "dirty source opened source layers"
    );
}

#[tokio::test]
async fn b1_certification_dangling_journal_refuses_before_observation() {
    let f = certification_fixture().await;
    let transition = std::sync::Arc::new(
        crate::server_transition::TransitionGuard::try_acquire(&f.dirs).unwrap(),
    );
    let intent = crate::headless::publication::WriteIntent::new(
        "cert-dangling-journal",
        None,
        vec![crate::headless::publication::source_fact_absent(
            "BepInEx/plugins/ghost.dll",
        )],
        None,
    )
    .with_metadata(crate::headless::publication::MetadataEvidence::new(
        crate::headless::publication::MetadataState::Unrelated,
        crate::headless::publication::MetadataState::Unrelated,
    ));
    crate::headless::publication::PublicationWrite::begin(
        &f.dirs,
        &f.db.lock(),
        &transition,
        intent,
    )
    .unwrap();
    f.db.lock()
        .conn()
        .execute(
            "UPDATE headless_publication SET active_id = NULL, active_kind = NULL WHERE id = 1",
            [],
        )
        .unwrap();
    let source_opens = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let mut source = f.source();
    source.observation_counter = Some(source_opens.clone());
    let error = crate::headless::publication::capture(&source, &transition)
        .await
        .err()
        .expect("unsealed journal without active ID must block certification");
    assert!(
        error.to_string().contains("unsealed publication intent"),
        "{error:#}"
    );
    assert_eq!(f.https.request_count(), 0, "dangling journal reached HTTP");
    assert_eq!(
        source_opens.load(Ordering::SeqCst),
        0,
        "dangling journal opened source layers"
    );
}

#[tokio::test]
async fn b1_certification_legacy_pending_refuses_before_observation() {
    let f = certification_fixture().await;
    f.db.lock()
        .insert_pending_update(404, 2, "2", "[]", "[]")
        .unwrap();
    let transition = std::sync::Arc::new(
        crate::server_transition::TransitionGuard::try_acquire(&f.dirs).unwrap(),
    );
    let before = f.snapshot();
    let source_opens = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let mut source = f.source();
    source.observation_counter = Some(source_opens.clone());
    let error = crate::headless::publication::capture(&source, &transition)
        .await
        .err()
        .expect("legacy pending update must block certification");
    assert!(error.to_string().contains("pending update"), "{error:#}");
    assert_eq!(f.https.request_count(), 0, "dirty source reached HTTP");
    assert_eq!(
        source_opens.load(Ordering::SeqCst),
        0,
        "pending source opened source layers"
    );
    assert_eq!(f.snapshot(), before, "refusal mutated source state");
}

#[path = "manifest/b1_boot.rs"]
mod b1_boot;
#[path = "manifest/b1_fleet.rs"]
mod b1_fleet;
#[path = "manifest/b1_switch.rs"]
mod b1_switch;

async fn certification_fixture() -> B1Publication {
    let fixture = B1Publication::new("SPT_Runtime").await;
    fixture.fresh("SPT_Runtime");
    fixture.https.set_body(B1_FULL);
    let runtime = fixture.dirs.spt_server.join("SPT_Runtime");
    std::fs::create_dir_all(runtime.join("SPT_Data/configs")).unwrap();
    std::fs::write(
        runtime.join("SPT_Data/configs/core.json"),
        r#"{"compatibleTarkovVersion":"0.16.9-40743"}"#,
    )
    .unwrap();
    std::fs::write(
        runtime.join("SPT.Server.deps.json"),
        r#"{"libraries":{"SPT.Server/4.1.6-RELEASE":{}}}"#,
    )
    .unwrap();
    fixture
}

#[tokio::test]
async fn b1_reviewed_untracked_retirement_seals_and_recertifies() {
    use crate::headless::b1::{self, generation, retirement};
    use wiremock::{
        matchers::{method, path_regex},
        Mock, ResponseTemplate,
    };
    let mut f = certification_fixture().await;
    for name in ["Core", "Headless"] {
        f.write(
            &format!("BepInEx/plugins/Fika/Fika.{name}.dll"),
            name.as_bytes(),
        );
    }
    let source = f.dirs.mod_overlay().join("BepInEx/plugins/Optional.dll");
    std::fs::create_dir_all(source.parent().unwrap()).unwrap();
    std::fs::write(&source, b"optional").unwrap();
    let config = crate::config::Config {
        server_container: Some("configured-server".into()),
        headless: Some(crate::config::HeadlessConfig {
            immutable_generations: true,
            ..Default::default()
        }),
        ..Default::default()
    };
    let context = |db| b1::Context {
        dirs: &f.dirs,
        manager: &f.manager,
        db,
        spt: &f.spt,
        config: &config,
    };
    let t = crate::server_transition::acquire(&f.dirs).await.unwrap();
    let old = generation::publish(context(&f.db), &t).await.unwrap();
    drop(t);
    let ids = retirement::units(&f.dirs).unwrap();
    assert_eq!(ids.len(), 1);
    let preview = retirement::preview(&f.dirs, &f.db.lock(), &ids[0]).unwrap();
    let review = preview["review_digest"].as_str().unwrap();
    let offline = wiremock::MockServer::start().await;
    let stopped = crate::container::ContainerManager::with_test_connection(
        bollard::Docker::connect_with_http(&offline.uri(), 10, bollard::API_DEFAULT_VERSION)
            .unwrap(),
        Default::default(),
        Default::default(),
    );
    Mock::given(method("GET")).and(path_regex(r"/containers/configured-server/json$"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"Id":"a".repeat(64),"Config":{"Labels":{"managed-by":"quma"}},"State":{"Status":"exited","Running":false}})))
        .expect(1).mount(&offline).await;
    let db = std::sync::Arc::get_mut(&mut f.db).unwrap().get_mut();
    retirement::apply(&f.dirs, &config, &stopped, db, &ids[0], review)
        .await
        .unwrap();
    assert!(!source.exists());
    assert!(db.headless_publication().unwrap().active.is_none());
    drop(stopped);
    let t = crate::server_transition::acquire(&f.dirs).await.unwrap();
    let next = generation::publish(
        b1::Context {
            dirs: &f.dirs,
            manager: &f.manager,
            db: &f.db,
            spt: &f.spt,
            config: &config,
        },
        &t,
    )
    .await
    .unwrap();
    assert_ne!(old.id, next.id);
    assert!(next.files.iter().all(|e| !e.path.ends_with("Optional.dll")));
}

#[tokio::test]
async fn b1_generation_publishes_reopens_and_reuses_one_tree_for_two_clients() {
    use crate::headless::b1::{self, generation, private};
    let f = certification_fixture().await;
    for name in ["Core", "Headless"] {
        f.write(
            &format!("BepInEx/plugins/Fika/Fika.{name}.dll"),
            name.as_bytes(),
        );
    }
    f.write("BepInEx/config/Example.cfg", b"default");
    let config = crate::config::Config {
        server_container: Some("configured-server".into()),
        headless: Some(crate::config::HeadlessConfig {
            immutable_generations: true,
            ..Default::default()
        }),
        ..Default::default()
    };
    let ctx = b1::Context {
        dirs: &f.dirs,
        manager: &f.manager,
        db: &f.db,
        spt: &f.spt,
        config: &config,
    };
    let t = crate::server_transition::acquire(&f.dirs).await.unwrap();
    let g = generation::publish(ctx, &t).await.unwrap();
    generation::revalidate(ctx, &t, &g).await.unwrap();
    assert_eq!(generation::desired(&f.dirs).unwrap().unwrap(), g);
    assert_eq!(generation::publish(ctx, &t).await.unwrap().id, g.id);
    let root = b1::tree(&f.dirs, &g.id);
    assert_eq!(
        std::fs::read(root.join("BepInEx/plugins/Fika/Fika.Core.dll")).unwrap(),
        b"Core"
    );
    assert!(!root.join("BepInEx/config/Example.cfg").exists());
    std::fs::create_dir_all(&f.dirs.headless_base).unwrap();
    for i in [1, 2] {
        let mut v = b1::View::new(i);
        let upper = b1::upper(&f.dirs, i);
        private::prepare(&f.dirs, &f.dirs.headless_base, &mut v, &g).unwrap();
        assert!(!upper.join("BepInEx/plugins").exists());
        let cfg = upper.join("BepInEx/config/Example.cfg");
        assert_eq!(std::fs::read(&cfg).unwrap(), b"default");
        std::fs::write(&cfg, [i as u8]).unwrap();
        private::prepare(&f.dirs, &f.dirs.headless_base, &mut v, &g).unwrap();
        assert_eq!(std::fs::read(cfg).unwrap(), [i as u8]);
    }
    f.write("BepInEx/plugins/new.dll", b"next");
    assert!(generation::revalidate(ctx, &t, &g).await.is_err());
    let next = generation::publish(ctx, &t).await.unwrap();
    assert_ne!(next.id, g.id);
    assert!(!root.join("BepInEx/plugins/new.dll").exists());
    assert_eq!(generation::reopen(&f.dirs, &g.id).unwrap(), g);
}

#[tokio::test]
async fn b1_certification_capture_and_revalidate_bind_source_stamp() {
    let f = certification_fixture().await;
    let transition = std::sync::Arc::new(
        crate::server_transition::TransitionGuard::try_acquire(&f.dirs).unwrap(),
    );
    let captured = crate::headless::publication::capture(&f.source(), &transition).await;
    assert!(
        captured.is_ok(),
        "complete synthetic certification failed: {}",
        captured
            .as_ref()
            .err()
            .map_or_else(|| "no error".to_owned(), |e| format!("{e:#}"))
    );
    let captured = captured.unwrap();
    let prior = crate::headless::publication::PriorCertification::from_certified(&captured);
    assert!(!prior.locators.is_empty());
    assert!(crate::headless::publication::capture_with_prior(
        &f.source(),
        &transition,
        Some(&prior)
    )
    .await
    .is_ok());
    let requests = f.https.request_count();
    f.db.lock()
        .insert_mod(None, None, "after-capture", None, "1", "local", None, None)
        .unwrap();
    let revalidation = captured.revalidate(&f.source(), &transition).await;
    assert!(
        revalidation.is_err(),
        "revalidation accepted a changed source stamp"
    );
    assert_eq!(
        f.https.request_count(),
        requests,
        "stale stamp reached HTTP observation"
    );
    let source_opens = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let mut source = f.source();
    source.observation_counter = Some(source_opens.clone());
    let clean_capture = crate::headless::publication::capture(&source, &transition)
        .await
        .expect("source remains certifiable after metadata-only insert");
    let before_observation = source_opens.load(Ordering::SeqCst);
    let before_pending = f.https.request_count();
    f.db.lock()
        .insert_pending_update(405, 2, "2", "[]", "[]")
        .unwrap();
    assert!(clean_capture
        .revalidate(&f.source(), &transition)
        .await
        .is_err());
    assert_eq!(
        f.https.request_count(),
        before_pending,
        "new pending marker reached HTTP"
    );
    assert_eq!(
        source_opens.load(Ordering::SeqCst),
        before_observation,
        "new pending marker opened source layers during revalidation"
    );
}

#[tokio::test]
async fn b1_certification_history_allows_verified_registered_reinstall() {
    let f = certification_fixture().await;
    let transition = std::sync::Arc::new(
        crate::server_transition::TransitionGuard::try_acquire(&f.dirs).unwrap(),
    );
    let initial = crate::headless::publication::capture(&f.source(), &transition)
        .await
        .unwrap();
    let prior = crate::headless::publication::PriorCertification::from_certified(&initial);
    let old = crate::headless::publication::source_fact_from_file_at_layer(
        &f.dirs,
        crate::headless::publication::SourceLayer::Installed,
        "BepInEx/plugins/Unrelated.dll",
    )
    .unwrap();
    let replacement_path = "BepInEx/plugins/Unrelated.dll";
    let write = crate::headless::publication::PublicationWrite::begin(
        &f.dirs,
        &f.db.lock(),
        &transition,
        crate::headless::publication::WriteIntent::new(
            "cert-history-remove-a",
            None,
            vec![crate::headless::publication::source_fact_absent(
                replacement_path,
            )],
            None,
        )
        .with_before(vec![old.clone()])
        .with_metadata(crate::headless::publication::MetadataEvidence::new(
            crate::headless::publication::MetadataState::Unrelated,
            crate::headless::publication::MetadataState::Unrelated,
        ))
        .with_retirements(vec![crate::headless::publication::RetirementWitness {
            source_path: replacement_path.into(),
            prior_sha256: old.sha256.clone().unwrap(),
            role: "plugin".into(),
            reason: "removed before reinstall".into(),
        }]),
    )
    .unwrap();
    std::fs::remove_file(f.dirs.spt_server.join(replacement_path)).unwrap();
    write.seal(&f.db.lock(), &transition).unwrap();
    let intermediate = b"second retired version";
    f.write(replacement_path, intermediate);
    let intermediate_fact = crate::headless::publication::source_fact_from_file_at_layer(
        &f.dirs,
        crate::headless::publication::SourceLayer::Installed,
        replacement_path,
    )
    .unwrap();
    let second_removal = crate::headless::publication::PublicationWrite::begin(
        &f.dirs,
        &f.db.lock(),
        &transition,
        crate::headless::publication::WriteIntent::new(
            "cert-history-remove-b",
            None,
            vec![crate::headless::publication::source_fact_absent(
                replacement_path,
            )],
            None,
        )
        .with_before(vec![intermediate_fact.clone()])
        .with_metadata(crate::headless::publication::MetadataEvidence::new(
            crate::headless::publication::MetadataState::Unrelated,
            crate::headless::publication::MetadataState::Unrelated,
        ))
        .with_retirements(vec![crate::headless::publication::RetirementWitness {
            source_path: replacement_path.into(),
            prior_sha256: intermediate_fact.sha256.clone().unwrap(),
            role: "plugin".into(),
            reason: "second removal before registration".into(),
        }]),
    )
    .unwrap();
    std::fs::remove_file(f.dirs.spt_server.join(replacement_path)).unwrap();
    second_removal.seal(&f.db.lock(), &transition).unwrap();
    let bytes = b"positively registered replacement";
    let owner =
        f.db.lock()
            .insert_mod(
                None,
                None,
                "registered replacement",
                None,
                "2",
                "local",
                None,
                None,
            )
            .unwrap();
    f.db.lock()
        .insert_file(
            owner,
            replacement_path,
            Some(&crate::spt::mods::compute_hash_public(bytes)),
            Some(bytes.len() as i64),
        )
        .unwrap();
    f.write(replacement_path, bytes);
    let recaptured =
        crate::headless::publication::capture_with_prior(&f.source(), &transition, Some(&prior))
            .await;
    assert!(
        recaptured.is_ok(),
        "verified registered replacement after retirement must converge: {:#?}",
        recaptured.err()
    );
}

#[tokio::test]
async fn b1_certification_satisfied_fence_is_cleared_and_remains_revalidatable() {
    let f = certification_fixture().await;
    let fence = crate::headless::publication::BootFence::Previous(
        crate::headless::provisioning::inventory::Boot {
            id: "old-container".into(),
            started_at: "old-start".into(),
        },
    );
    f.db.lock()
        .conn()
        .execute(
            "UPDATE headless_publication SET boot_fence = ?1 WHERE id = 1",
            [serde_json::to_string(&fence).unwrap()],
        )
        .unwrap();
    let transition = std::sync::Arc::new(
        crate::server_transition::TransitionGuard::try_acquire(&f.dirs).unwrap(),
    );
    let certified = crate::headless::publication::capture(&f.source(), &transition)
        .await
        .unwrap();
    assert_eq!(f.db.lock().headless_publication().unwrap().fence, None);
    certified
        .revalidate(&f.source(), &transition)
        .await
        .unwrap();
}

#[tokio::test]
async fn b1_certification_false_fence_cas_blocks_capture() {
    let f = certification_fixture().await;
    let old_fence = crate::headless::publication::BootFence::Previous(
        crate::headless::provisioning::inventory::Boot {
            id: "old-container".into(),
            started_at: "old-start".into(),
        },
    );
    let db = f.db.clone();
    db.lock()
        .conn()
        .execute(
            "UPDATE headless_publication SET boot_fence = ?1 WHERE id = 1",
            [serde_json::to_string(&old_fence).unwrap()],
        )
        .unwrap();
    let replacement = serde_json::to_string(&crate::headless::publication::BootFence::Previous(
        crate::headless::provisioning::inventory::Boot {
            id: "new-container".into(),
            started_at: "new-start".into(),
        },
    ))
    .unwrap();
    crate::headless::publication::set_before_fence_clearance(move || {
        db.lock()
            .conn()
            .execute(
                "UPDATE headless_publication SET boot_fence = ?1 WHERE id = 1",
                [replacement],
            )
            .unwrap();
    });
    let transition = std::sync::Arc::new(
        crate::server_transition::TransitionGuard::try_acquire(&f.dirs).unwrap(),
    );
    let error = crate::headless::publication::capture(&f.source(), &transition)
        .await
        .err()
        .expect("superseding fence must block capture");
    assert!(error
        .to_string()
        .contains("boot fence changed before conditional clearance"));
    assert_eq!(
        f.db.lock().headless_publication().unwrap().fence,
        Some(crate::headless::publication::BootFence::Previous(
            crate::headless::provisioning::inventory::Boot {
                id: "new-container".into(),
                started_at: "new-start".into()
            },
        ),)
    );
}

#[tokio::test]
async fn b1_certification_capture_rejects_metadata_changed_during_observation() {
    let f = certification_fixture().await;
    let db = f.db.clone();
    f.https.set_first_action(move || {
        db.lock()
            .insert_mod(None, None, "during-capture", None, "1", "local", None, None)
            .unwrap();
    });
    let transition = std::sync::Arc::new(
        crate::server_transition::TransitionGuard::try_acquire(&f.dirs).unwrap(),
    );
    let result = crate::headless::publication::capture(&f.source(), &transition).await;
    assert!(
        result.is_err(),
        "capture accepted metadata changed mid-observation"
    );
    assert!(f.https.request_count() >= 1);
    assert!(f
        .db
        .lock()
        .get_mod_by_name_or_slug("during-capture")
        .unwrap()
        .is_some());
}

#[tokio::test]
async fn b1_fix_tracked_declaration_prefix_aliases() {
    use crate::headless::provisioning::inventory::observe;
    for runtime in ["SPT", "SPT_Runtime"] {
        for suffix in [
            "user/Mods/Fresh/bundles.json",
            "User/mods/Fresh/bundles/nested/A.bundle",
            "user/mods/Fresh/Bundles/A.bundle",
        ] {
            let f = B1Publication::new(runtime).await;
            {
                let db = f.db.lock();
                let owner = db
                    .insert_mod(None, None, "Fresh", None, "1", "local", None, None)
                    .unwrap();
                db.insert_file(owner, &format!("{runtime}/{suffix}"), None, None)
                    .unwrap();
            }
            let before = f.snapshot();
            assert!(
                observe(&f.source(), f.facts()).await.is_err(),
                "{runtime}/{suffix}: absent tracked declaration alias escaped classification"
            );
            assert_eq!(f.snapshot(), before);
        }
    }
}

#[tokio::test]
async fn b1_fix_sealed_declaration_replacement() {
    use crate::headless::provisioning::inventory::observe;
    for runtime in ["SPT", "SPT_Runtime"] {
        for stale in [false, true] {
            let f = B1Publication::new(runtime).await;
            let declaration = format!("{runtime}/user/mods/Retired/bundles.json");
            let original = br#"{"manifest":[]}"#;
            f.write(
                &declaration,
                if stale {
                    original
                } else {
                    br#"{"manifest":[{"key":"A.bundle"}]}"#
                },
            );
            f.write(
                &format!("{runtime}/user/mods/Retired/bundles/A.bundle"),
                b"replacement",
            );
            let mut facts = f.facts();
            let digest = format!("{:x}", sha2::Sha256::digest(original));
            facts
                .previous
                .insert(declaration.clone().into(), digest.clone());
            facts.sealed_removals.insert(declaration.into(), digest);
            let before = f.snapshot();
            let result = observe(&f.source(), facts).await;
            assert_eq!(
                result.as_ref().is_ok_and(|o| o.complete),
                stale,
                "{runtime}: removal evidence hid an effective replacement declaration"
            );
            assert_eq!(f.snapshot(), before);
        }
    }
}

#[tokio::test]
async fn b1_fix_retired_bundle_payload_replacement() {
    use crate::headless::provisioning::inventory::observe;
    for runtime in ["SPT", "SPT_Runtime"] {
        for stale in [false, true] {
            let f = B1Publication::new(runtime).await;
            let declaration = format!("{runtime}/user/mods/Retired/bundles.json");
            let payload = format!("{runtime}/user/mods/Retired/bundles/A.bundle");
            let manifest = br#"{"manifest":[{"key":"A.bundle"}]}"#;
            f.write(&declaration, manifest);
            f.write(&payload, if stale { b"original" } else { b"replaced" });
            let mut facts = f.facts();
            for (source, bytes) in [
                (declaration, manifest.as_slice()),
                (payload, b"original".as_slice()),
            ] {
                let digest = format!("{:x}", sha2::Sha256::digest(bytes));
                facts.previous.insert(source.clone().into(), digest.clone());
                facts.sealed_removals.insert(source.into(), digest);
            }
            let before = f.snapshot();
            let result = observe(&f.source(), facts).await;
            assert_eq!(
                result.as_ref().is_ok_and(|o| o.complete),
                stale,
                "{runtime}: retirement hid replacement bundle bytes"
            );
            if stale {
                assert!(result.unwrap().inventory.files.is_empty());
            }
            assert_eq!(f.snapshot(), before);
        }
    }
}

#[tokio::test]
async fn b1_fix_retired_declaration_limit() {
    use crate::headless::provisioning::inventory::observe;
    for runtime in ["SPT", "SPT_Runtime"] {
        let f = B1Publication::new(runtime).await;
        let path = format!("{runtime}/user/mods/Retired/bundles.json");
        let bytes = vec![b' '; 8 * 1024 * 1024 + 1];
        f.write(&path, &bytes);
        let mut facts = f.facts();
        facts
            .sealed_removals
            .insert(path.into(), format!("{:x}", sha2::Sha256::digest(&bytes)));
        let before = f.snapshot();
        let error = observe(&f.source(), facts)
            .await
            .err()
            .expect("retired declaration bypassed the metadata bound");
        assert!(
            format!("{error:#}").contains("exceeds metadata limit"),
            "{error:#}"
        );
        assert_eq!(f.snapshot(), before);
    }
}

#[tokio::test]
async fn b1_fix_first_http_root_replacement() {
    use crate::headless::provisioning::inventory::observe;
    for runtime in ["SPT", "SPT_Runtime"] {
        let f = B1Publication::new(runtime).await;
        let server = f.dirs.spt_server.clone();
        let old = f.dirs.root.join("retained-original-server");
        let expected = std::sync::Arc::new(std::sync::Mutex::new(None));
        let captured = expected.clone();
        let root = f.dirs.root.clone();
        f.https.set_first_action(move || {
            std::fs::rename(&server, old).unwrap();
            std::fs::create_dir_all(server.join(runtime)).unwrap();
            let mut snapshot = std::collections::BTreeMap::new();
            super::snapshot(&root, &root, &mut snapshot);
            *captured.lock().unwrap() = Some(snapshot);
        });
        assert!(
            observe(&f.source(), f.facts()).await.is_err(),
            "{runtime}: first HTTP read replaced a source root before it was retained"
        );
        assert_eq!(f.snapshot(), expected.lock().unwrap().take().unwrap());
    }
}

async fn second_scan_change(case: &str) {
    use crate::headless::provisioning::inventory::observe;
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    };
    use wiremock::{
        matchers::{method, path_regex},
        Mock, ResponseTemplate,
    };
    for runtime in ["SPT", "SPT_Runtime"] {
        let f = B1Publication::new(runtime).await;
        f.write("BepInEx/plugins/Stable.dll", b"unchanged");
        let owner =
            f.db.lock()
                .insert_mod(None, None, "Metadata", None, "1", "local", None, None)
                .unwrap();
        let changed = Arc::new(AtomicBool::new(false));
        let boot_state = changed.clone();
        let expected_bind = format!("{}:/opt/server:rw,Z", f.dirs.spt_runtime().display());
        Mock::given(method("GET")).and(path_regex(r"/containers/configured-server/json$")).respond_with(move |_: &wiremock::Request| {
            ResponseTemplate::new(200).set_body_json(serde_json::json!({"Id":if boot_state.load(Ordering::SeqCst) {"b".repeat(64)} else {"a".repeat(64)},"Config":{"Labels":{"managed-by":"quma"}},"State":{"Status":"running","Running":true,"Paused":false,"Restarting":false,"StartedAt":"2026-12-13T10:00:00Z"},"HostConfig":{"Binds":[expected_bind]},"Mounts":[]}))
        }).with_priority(1).mount(&f._docker).await;
        std::fs::write(f.dirs.root.join("b1-hold-revalidation"), b"").unwrap();
        let root = f.dirs.root.clone();
        let db = f.db.clone();
        let loaded = f.https.loaded_body_handle();
        let case_owned = case.to_owned();
        let actor = std::thread::spawn(move || {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while !root.join("b1-revalidation-held").exists() {
                assert!(
                    std::time::Instant::now() < deadline,
                    "second scan did not reach barrier"
                );
                std::thread::sleep(std::time::Duration::from_millis(2));
            }
            match case_owned.as_str() {
                "boot" => changed.store(true, Ordering::SeqCst),
                "metadata" => {
                    db.lock()
                        .conn()
                        .execute(
                            "UPDATE installed_mods SET disabled = 1 WHERE id = ?1",
                            [owner],
                        )
                        .unwrap();
                }
                "loaded" => {
                    *loaded.lock().unwrap() = r#"{"Response":{"late-guid":{"Name":"Late"}}}"#
                }
                _ => unreachable!(),
            }
            std::fs::write(root.join("b1-release-revalidation"), b"").unwrap();
            let mut snapshot = std::collections::BTreeMap::new();
            super::snapshot(&root, &root, &mut snapshot);
            snapshot
        });
        let result = observe(&f.source(), f.facts()).await;
        let after_actor = actor.join().unwrap();
        let error = result.err().unwrap_or_else(|| {
            panic!("{runtime} {case}: final evidence checks ran before the second bulk scan")
        });
        let expected = if case == "metadata" {
            "metadata changed during observation"
        } else {
            "boot or loaded mod set changed"
        };
        assert!(
            error.to_string().contains(expected),
            "{runtime} {case}: {error:#}"
        );
        assert_eq!(f.snapshot(), after_actor);
        assert!(f
            ._docker
            .received_requests()
            .await
            .unwrap()
            .iter()
            .all(|r| r.method == "GET"));
    }
}

#[tokio::test]
async fn b1_fix_second_scan_boot() {
    second_scan_change("boot").await;
}
#[tokio::test]
async fn b1_fix_second_scan_metadata() {
    second_scan_change("metadata").await;
}
#[tokio::test]
async fn b1_fix_second_scan_loaded() {
    second_scan_change("loaded").await;
}

const B1_SUBSET: &str =
    r#"[{"ModPath":"user/mods/Fresh","FileName":"nested/A.bundle","Crc":891568578,"Size":3}]"#;
const B1_FULL: &str = r#"[{"ModPath":"user/mods/Fresh","FileName":"nested/A.bundle","Crc":891568578,"Size":3},{"ModPath":"user/mods/Fresh","FileName":"nested/B.bundle","Crc":891568578,"Size":3}]"#;

#[tokio::test]
async fn b1_input_fresh_subset() {
    use crate::headless::provisioning::inventory::observe;
    let f = B1Publication::new("SPT_Runtime").await;
    f.fresh("SPT_Runtime");
    f.https.set_body(B1_SUBSET);
    let before = f.snapshot();
    let observation = observe(&f.source(), f.facts()).await.unwrap();
    let live_reads = f.https.requests.load(Ordering::SeqCst);
    assert_eq!(live_reads, 2);
    assert_eq!(observation.missing_keys, ["nested/B.bundle"]);
    assert!(!observation.complete);
    assert!(observation
        .inventory
        .files
        .contains_key(std::path::Path::new("BepInEx/plugins/Unrelated.dll")));
    let after = f.snapshot();
    let private_writes = after
        .iter()
        .filter(|(path, value)| before.get(*path) != Some(*value))
        .count();
    let requests = f._docker.received_requests().await.unwrap();
    let starts = requests
        .iter()
        .filter(|request| request.url.path().ends_with("/start"))
        .count();
    assert_eq!((private_writes, starts), (0, 0));
    assert_eq!(after, before);
    assert!(requests.iter().all(|request| request.method == "GET"
        && request
            .url
            .path()
            .ends_with("/containers/configured-server/json")));
}

#[tokio::test]
async fn b1_input_full_and_empty_controls_both_layouts() {
    use crate::headless::provisioning::inventory::observe;
    for runtime in ["SPT", "SPT_Runtime"] {
        let f = B1Publication::new(runtime).await;
        f.write(
            &format!("{runtime}/user/mods/Empty/bundles.json"),
            br#"{"manifest":[]}"#,
        );
        let empty = observe(&f.source(), f.facts()).await.unwrap();
        let genuinely_empty_control_accepted = empty.complete && empty.inventory.files.is_empty();
        assert!(
            !empty.launch_eligible,
            "completeness is not launch eligibility"
        );
        f.fresh(runtime);
        f.https.set_body(B1_FULL);
        f.write("BepInEx/config/default.cfg", b"seed only");
        f.write("BepInEx/plugins/resources/payload.dat", b"resource");
        let before = f.snapshot();
        let full = observe(&f.source(), f.facts()).await.unwrap();
        let full_control_accepted = full.complete;
        assert!(full_control_accepted && genuinely_empty_control_accepted);
        assert!(full
            .inventory
            .files
            .contains_key(std::path::Path::new(&format!(
                "{runtime}/user/cache/bundles/352441C2/nested/B.bundle"
            ))));
        assert!(!full
            .inventory
            .files
            .contains_key(std::path::Path::new("BepInEx/config/default.cfg")));
        assert_eq!(full.defaults.len(), 1);
        assert!(full.inventory.files.contains_key(std::path::Path::new(
            "BepInEx/plugins/resources/payload.dat"
        )));
        assert_eq!(f.snapshot(), before);
    }
}

#[tokio::test]
async fn b1_input_server_bundles_ignore_client_group_exclusion() {
    use crate::headless::provisioning::inventory::{observe, Availability};
    let f = B1Publication::new("SPT_Runtime").await;
    f.fresh("SPT_Runtime");
    f.https.set_body(B1_FULL);
    {
        let db = f.db.lock();
        let id = db
            .insert_mod(None, None, "Fresh", None, "1", "local", None, None)
            .unwrap();
        let group = db
            .insert_group("Excluded", "excluded", "optional", true)
            .unwrap();
        db.set_mod_group(id, Some(group)).unwrap();
        for path in [
            "BepInEx/plugins/Unrelated.dll",
            "SPT_Runtime/user/mods/Fresh/bundles.json",
            "SPT_Runtime/user/mods/Fresh/bundles/nested/A.bundle",
            "SPT_Runtime/user/mods/Fresh/bundles/nested/B.bundle",
        ] {
            let bytes = std::fs::read(f.dirs.spt_server.join(path)).unwrap();
            let hash = format!("{:032x}", xxhash_rust::xxh3::xxh3_128(&bytes));
            db.insert_file(id, path, Some(&hash), Some(bytes.len() as i64))
                .unwrap();
        }
    }
    let observed = observe(&f.source(), f.facts()).await.unwrap();
    assert!(observed.complete);
    assert_eq!(observed.declarations.len(), 2);
    assert_eq!(observed.inventory.files.len(), 2);
    assert_eq!(
        observed.availability[std::path::Path::new("BepInEx/plugins/Unrelated.dll")],
        Availability::Exclude
    );
}

#[tokio::test]
async fn b1_input_namespace_root_alias() {
    use crate::headless::provisioning::inventory::observe;
    for alias in [
        "bepinex/plugins/A.dll",
        "BepInEx/Plugins/A.dll",
        "SPT_Runtime/user/Mods/A/bundles.json",
    ] {
        let f = B1Publication::new("SPT_Runtime").await;
        f.write(alias, b"unrecognized alias");
        assert!(
            observe(&f.source(), f.facts()).await.is_err(),
            "aliased publication namespace was silently omitted: {alias}"
        );
    }
}

#[tokio::test]
async fn b1_input_declaration_and_response_refusals() {
    use crate::headless::provisioning::inventory::observe;
    for case in [
        "extra-only",
        "wrong-crc",
        "wrong-size",
        "malformed",
        "over-limit",
        "global-conflict",
        "key-alias",
        "mod-alias",
        "mask",
        "changed-response",
    ] {
        let f = B1Publication::new("SPT_Runtime").await;
        f.fresh("SPT_Runtime");
        f.https.set_body(B1_FULL);
        match case {
            "extra-only" => f.https.set_body(r#"[{"ModPath":"user/mods/Fresh","FileName":"nested/C.bundle","Crc":891568578,"Size":3}]"#),
            "wrong-crc" => f.https.set_body(r#"[{"ModPath":"user/mods/Fresh","FileName":"nested/A.bundle","Crc":891568579,"Size":3}]"#),
            "wrong-size" => f.https.set_body(r#"[{"ModPath":"user/mods/Fresh","FileName":"nested/A.bundle","Crc":891568578,"Size":4}]"#),
            "malformed" => f.write("SPT_Runtime/user/mods/Fresh/bundles.json", b"{invalid"),
            "over-limit" => f.write("SPT_Runtime/user/mods/Fresh/bundles.json", &vec![b' '; 8 * 1024 * 1024 + 1]),
            "global-conflict" | "mod-alias" => {
                let directory = if case == "mod-alias" { "fresh" } else { "Other" };
                f.write(&format!("SPT_Runtime/user/mods/{directory}/bundles.json"), br#"{"manifest":[{"key":"nested/A.bundle"}]}"#);
                f.write(&format!("SPT_Runtime/user/mods/{directory}/bundles/nested/A.bundle"), b"other");
            }
            "key-alias" => f.write("SPT_Runtime/user/mods/Fresh/bundles.json", br#"{"manifest":[{"key":"nested/A.bundle"},{"key":"nested/a.bundle"}]}"#),
            "mask" => {
                let path = f.dirs.mod_overlay().join("SPT_Runtime/user/mods/Fresh/.wh.bundles.json");
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                std::fs::write(path, b"").unwrap();
            }
            "changed-response" => f.https.set_second_body(B1_SUBSET),
            _ => unreachable!(),
        }
        let before = f.snapshot();
        let observed = observe(&f.source(), f.facts()).await;
        let expected_error = match case {
            "malformed" => Some("invalid bundle declaration"),
            "over-limit" => Some("exceeds metadata limit"),
            "global-conflict" => Some("conflicting global bundle key"),
            "key-alias" => Some("duplicate or aliased declared bundle key"),
            "mod-alias" => Some("aliased bundle declarations"),
            "mask" => Some("deleted in an installation layer"),
            _ => None,
        };
        match (observed, expected_error) {
            (Ok(observation), None) => {
                assert!(!observation.complete, "{case} admitted incomplete input")
            }
            (Err(error), Some(context)) => {
                assert!(format!("{error:#}").contains(context), "{case}: {error:#}")
            }
            (Err(error), None) => panic!("{case}: unexpected observation error: {error:#}"),
            (Ok(_), Some(context)) => panic!("{case}: missing refusal {context}"),
        }
        assert_eq!(f.snapshot(), before, "{case}");
    }
}

async fn run_case(f: super::super::Fixture, case: CaseSpec) {
    assert_eq!(
        std::env::var("QUMA_TASK2_CASE").unwrap(),
        format!("diagnostic-publication-manifest-{}", case.id)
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
        let policy = PolicySnapshot::load(&f.db.lock()).unwrap();
        let guard = crate::headless::exclusions::test_support::preparation_guard(&f.dirs, 1).unwrap();
        super::super::super::reconcile_private_overlay(&f.dirs, &policy, 1, &guard).unwrap();
        drop(guard);
        let guard = crate::headless::exclusions::test_support::preparation_guard(&f.dirs, 1).unwrap();
        lifecycle::start_locked(&f.manager, &f.dirs, &spt, &f.db, 1, guard).await.unwrap();
        assert_eq!(server.requests.load(Ordering::SeqCst), 1);
        assert_request_time(&f.dirs);
        let baseline = trace(&f.dirs);
        assert_eq!(baseline.iter().filter(|s| s.contains("/start")).count(), 1);
        assert_eq!(baseline.iter().filter(|s| s.contains("/stop")).count(), 0);
        let receipt = std::fs::read(f.dirs.root.join("headless-policy/client-1/preparation.json")).unwrap();
        assert!(!receipt.is_empty());
        let guard = crate::headless::exclusions::test_support::preparation_guard(&f.dirs, 1).unwrap();
        guard.validate(&f.dirs, 1).unwrap();
        f.manager.stop("fika-headless-1").await.unwrap();
        guard.validate(&f.dirs, 1).unwrap();
        drop(guard);
        *server.body.lock().unwrap() = case.body;
        let before = protected_snapshot(&f.dirs);
        let prior = trace(&f.dirs);
        assert_eq!(prior.iter().filter(|s| s.contains("/stop")).count(), 1);
        let prior_requests = server.requests.load(Ordering::SeqCst);
        assert_eq!(prior_requests, 1);
        println!("MANIFEST_BASELINE id={} https_port={} https_requests={} receipt_sha256={:x} receipt_bytes={} protected_paths={} root_ids={:?} docker_trace={prior:?}",
            case.id, server.port, prior_requests, sha2::Sha256::digest(&receipt), receipt.len(), before.0.len(), before.1);
        let guard = crate::headless::exclusions::test_support::preparation_guard(&f.dirs, 1).unwrap();
        let result = lifecycle::start_locked(&f.manager, &f.dirs, &spt, &f.db, 1, guard).await;
        let after = trace(&f.dirs);
        assert_eq!(server.requests.load(Ordering::SeqCst), prior_requests + 1, "case={} not refetched", case.id);
        let served = server.served.lock().unwrap().clone();
        assert_eq!(served.len(), 2);
        assert_eq!(served[0], (format!("{:x}", sha2::Sha256::digest(VALID.as_bytes())), VALID.len()));
        assert_eq!(served[1], (case.sha256.to_owned(), case.size), "case={} served wrong bytes", case.id);
        let delta = &after[prior.len()..];
        if case.stage == "control" {
            result.unwrap_or_else(|error| panic!("case={} positive refused: {error:#}", case.id));
            assert_eq!(delta.iter().filter(|s| s.contains("/start")).count(), 1);
            assert!(delta.iter().all(|s| s.contains("/json") || s.contains("/start")), "control lifecycle delta: {delta:?}");
            assert_request_time(&f.dirs);
            // The receipt may be refreshed; the declared identity and complete
            // membership are checked by the independent request-time oracle.
            let after_snapshot = protected_snapshot(&f.dirs);
            assert_eq!(after_snapshot, before, "case={} positive changed durable state", case.id);
        } else {
            let error = result.expect_err("invalid manifest started");
            let full = format!("{error:#}");
            assert!(full.contains(case.context), "case={} stage={} wrong refusal: {full}", case.id, case.stage);
            assert!(delta.iter().all(|s| s == "GET /containers/fika-headless-1/json HTTP/1.1"), "case={} refusal Docker writes: {delta:?}", case.id);
            assert_eq!(std::fs::read(f.dirs.root.join("headless-policy/client-1/preparation.json")).unwrap(), receipt);
            assert_eq!(protected_snapshot(&f.dirs), before, "case={} refusal changed state", case.id);
            println!("MANIFEST_ERROR id={} stage={} context={} actual={full}", case.id, case.stage, case.context);
        }
        println!("MANIFEST_WITNESS id={} stage={} baseline_https=1 baseline_start=1 intentional_stop=1 second_https=1 served_sha256={} served_size={} second_outcome={} docker_delta={delta:?} receipt_bytes={} protected_paths={} root_ids={:?} state_preserved=true", case.id, case.stage, case.sha256, case.size, if case.stage == "control" { "start" } else { "refusal" }, receipt.len(), before.0.len(), before.1);
    }).catch_unwind().await;
    let join = server.stop_join();
    let closed = std::net::TcpStream::connect(("127.0.0.1", server.port)).is_err();
    println!(
        "MANIFEST_HTTPS_CLEANUP id={} joined={} closed={closed}",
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
