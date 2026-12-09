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
    CaseSpec { id: "valid-control", body: "[{\"Crc\":3548996088,\"FileName\":\"layer.bundle\",\"ModPath\":\"SPT_Runtime/user/mods/LayerProbe/bundles/layer.bundle\",\"Size\":15}]", sha256: "d0202ee9bb74b0e58cfddc1291dccac1a6bfe37fa4ac4877b963c52fe5b727f8", size: 122, stage: "control", context: "" },
    CaseSpec { id: "missing-modpath", body: "[{\"Crc\":3548996088,\"FileName\":\"layer.bundle\",\"Size\":15}]", sha256: "6971fa1db5bc18c9fc6351bf79aac7972d35d1ef33cee9951ea8717f576667b4", size: 56, stage: "typed_decode", context: "invalid SPT bundle manifest" },
    CaseSpec { id: "modpath-null", body: "[{\"Crc\":3548996088,\"FileName\":\"layer.bundle\",\"ModPath\":null,\"Size\":15}]", sha256: "2d467ffb5ae52b8037f69908f281dacc614de7dd16a4cb3354802e66f5582b4a", size: 71, stage: "typed_decode", context: "invalid SPT bundle manifest" },
    CaseSpec { id: "modpath-wrong-type", body: "[{\"Crc\":3548996088,\"FileName\":\"layer.bundle\",\"ModPath\":123,\"Size\":15}]", sha256: "e58d88742d504cab771be505b9180ed9024ba80c6d5cbad9b4e0065c5cd70295", size: 70, stage: "typed_decode", context: "invalid SPT bundle manifest" },
    CaseSpec { id: "missing-filename", body: "[{\"Crc\":3548996088,\"ModPath\":\"SPT_Runtime/user/mods/LayerProbe/bundles/layer.bundle\",\"Size\":15}]", sha256: "de1a606b3012ccca0a1581ca3698d790c85812008f02fb26d8a8973eeb746f3e", size: 96, stage: "typed_decode", context: "invalid SPT bundle manifest" },
    CaseSpec { id: "filename-null", body: "[{\"Crc\":3548996088,\"FileName\":null,\"ModPath\":\"SPT_Runtime/user/mods/LayerProbe/bundles/layer.bundle\",\"Size\":15}]", sha256: "5018ac9db5c6a9a0355de9f54639cd836c39f86ea47a6688bf744c80195733db", size: 112, stage: "typed_decode", context: "invalid SPT bundle manifest" },
    CaseSpec { id: "filename-wrong-type", body: "[{\"Crc\":3548996088,\"FileName\":123,\"ModPath\":\"SPT_Runtime/user/mods/LayerProbe/bundles/layer.bundle\",\"Size\":15}]", sha256: "3e1be9a74b86e0049b0596ab6f28bacac92dd0623d1b9e797604e7ba0eefd07b", size: 111, stage: "typed_decode", context: "invalid SPT bundle manifest" },
    CaseSpec { id: "missing-crc", body: "[{\"FileName\":\"layer.bundle\",\"ModPath\":\"SPT_Runtime/user/mods/LayerProbe/bundles/layer.bundle\",\"Size\":15}]", sha256: "bd274e14d7ad2b60399af01f7337f5b2a3917faa919c0f1edc506c4fff4e18e8", size: 105, stage: "typed_decode", context: "invalid SPT bundle manifest" },
    CaseSpec { id: "crc-null", body: "[{\"Crc\":null,\"FileName\":\"layer.bundle\",\"ModPath\":\"SPT_Runtime/user/mods/LayerProbe/bundles/layer.bundle\",\"Size\":15}]", sha256: "863eca08a406b6edd8e6fe0211fd88dc6b609375338057e40c6f375a89eb39f4", size: 116, stage: "typed_decode", context: "invalid SPT bundle manifest" },
    CaseSpec { id: "crc-wrong-type", body: "[{\"Crc\":\"15\",\"FileName\":\"layer.bundle\",\"ModPath\":\"SPT_Runtime/user/mods/LayerProbe/bundles/layer.bundle\",\"Size\":15}]", sha256: "309f46be436ef3aff081c8019f83b9abfbc8fea67d85a48a7b6846fc05ea303c", size: 116, stage: "typed_decode", context: "invalid SPT bundle manifest" },
    CaseSpec { id: "missing-size", body: "[{\"Crc\":3548996088,\"FileName\":\"layer.bundle\",\"ModPath\":\"SPT_Runtime/user/mods/LayerProbe/bundles/layer.bundle\"}]", sha256: "31c2d885af8d3d9006f2f663f861be231cf456804e95d9758a71c7fce724c354", size: 112, stage: "typed_decode", context: "invalid SPT bundle manifest" },
    CaseSpec { id: "size-null", body: "[{\"Crc\":3548996088,\"FileName\":\"layer.bundle\",\"ModPath\":\"SPT_Runtime/user/mods/LayerProbe/bundles/layer.bundle\",\"Size\":null}]", sha256: "1f3498a1e834fd2cd5315be61ebc96f52cba9598ce383cdc85b187909423915b", size: 124, stage: "typed_decode", context: "invalid SPT bundle manifest" },
    CaseSpec { id: "size-wrong-type", body: "[{\"Crc\":3548996088,\"FileName\":\"layer.bundle\",\"ModPath\":\"SPT_Runtime/user/mods/LayerProbe/bundles/layer.bundle\",\"Size\":\"15\"}]", sha256: "763f3097633acd205c062f3d4077b6e6acfdc4543b238c9c18dd6b6e54834805", size: 124, stage: "typed_decode", context: "invalid SPT bundle manifest" },
    CaseSpec { id: "crc-negative", body: "[{\"Crc\":-1,\"FileName\":\"layer.bundle\",\"ModPath\":\"SPT_Runtime/user/mods/LayerProbe/bundles/layer.bundle\",\"Size\":15}]", sha256: "2089019687ffc347a762fbcc974b72f9340041199df1c849e374bba36d083443", size: 114, stage: "typed_decode", context: "invalid SPT bundle manifest" },
    CaseSpec { id: "crc-u32-overflow", body: "[{\"Crc\":4294967296,\"FileName\":\"layer.bundle\",\"ModPath\":\"SPT_Runtime/user/mods/LayerProbe/bundles/layer.bundle\",\"Size\":15}]", sha256: "60bfa1f107372412c025622f0fa046300f07bdd27508f7e5b3d4738c36415678", size: 122, stage: "typed_decode", context: "invalid SPT bundle manifest" },
    CaseSpec { id: "size-negative", body: "[{\"Crc\":3548996088,\"FileName\":\"layer.bundle\",\"ModPath\":\"SPT_Runtime/user/mods/LayerProbe/bundles/layer.bundle\",\"Size\":-1}]", sha256: "d4f7ccf2e28c3fb594a12d9f22d786eb9a06f359ccd8ffc3da7d4a0d1fcae2dc", size: 122, stage: "typed_decode", context: "invalid SPT bundle manifest" },
    CaseSpec { id: "size-u64-overflow", body: "[{\"Crc\":3548996088,\"FileName\":\"layer.bundle\",\"ModPath\":\"SPT_Runtime/user/mods/LayerProbe/bundles/layer.bundle\",\"Size\":18446744073709551616}]", sha256: "28636e3bf15c3caa077f7e53821f6fc265b2e407766d0d85e25d4778da562e0a", size: 140, stage: "typed_decode", context: "invalid SPT bundle manifest" },
    CaseSpec { id: "absolute-source", body: "[{\"Crc\":3548996088,\"FileName\":\"layer.bundle\",\"ModPath\":\"/SPT_Runtime/user/mods/LayerProbe/bundles/layer.bundle\",\"Size\":15}]", sha256: "b49a2192f8cdf66a8bf2bde00f9704bbc2da6bef68b689d2d2af98ff74ecb3d3", size: 123, stage: "inventory_semantics", context: "unsafe relative filesystem path" },
    CaseSpec { id: "source-parent-traversal", body: "[{\"Crc\":3548996088,\"FileName\":\"layer.bundle\",\"ModPath\":\"SPT_Runtime/user/mods/LayerProbe/bundles/../layer.bundle\",\"Size\":15}]", sha256: "de4448500e66e45aa9ae45336f2a7db6de32cd43f0a9b73fe4182ac79d192d28", size: 125, stage: "inventory_semantics", context: "unsafe relative filesystem path" },
    CaseSpec { id: "source-wrong-root", body: "[{\"Crc\":3548996088,\"FileName\":\"layer.bundle\",\"ModPath\":\"SPT_Runtime/user/cache/LayerProbe/bundles/layer.bundle\",\"Size\":15}]", sha256: "9d8314d75ac4f04175dc08278eb2b9d56f078ebf7461e16a8236ed3916cb9d2c", size: 123, stage: "inventory_semantics", context: "unsafe or inconsistent SPT bundle path" },
    CaseSpec { id: "filename-with-parent", body: "[{\"Crc\":3548996088,\"FileName\":\"../layer.bundle\",\"ModPath\":\"SPT_Runtime/user/mods/LayerProbe/bundles/layer.bundle\",\"Size\":15}]", sha256: "4942e211bbb1865f0b6e7b8034e44451e1c9ce367d16b1bd9438be5747e1beb9", size: 125, stage: "inventory_semantics", context: "unsafe relative filesystem path" },
    CaseSpec { id: "filename-not-leaf", body: "[{\"Crc\":3548996088,\"FileName\":\"nested/layer.bundle\",\"ModPath\":\"SPT_Runtime/user/mods/LayerProbe/bundles/layer.bundle\",\"Size\":15}]", sha256: "2e15adff6ab276de17718c56d5b0e9ccb5c14b6a1d86ebc7bb64aa562573c6d1", size: 129, stage: "inventory_semantics", context: "unsafe or inconsistent SPT bundle path" },
    CaseSpec { id: "filename-source-disagreement", body: "[{\"Crc\":3548996088,\"FileName\":\"other.bundle\",\"ModPath\":\"SPT_Runtime/user/mods/LayerProbe/bundles/layer.bundle\",\"Size\":15}]", sha256: "b4f892a9439a07bb791194473b502dbd4190d7cba6d08d057c5cc944813d1456", size: 122, stage: "inventory_semantics", context: "unsafe or inconsistent SPT bundle path" },
    CaseSpec { id: "crc-mismatch", body: "[{\"Crc\":3548996089,\"FileName\":\"layer.bundle\",\"ModPath\":\"SPT_Runtime/user/mods/LayerProbe/bundles/layer.bundle\",\"Size\":15}]", sha256: "d760cc26c5f8a4ab837e3774e9d72bf3331ffb06e926b1a476c38c0bb8d31ab0", size: 122, stage: "source_verification", context: "bundle CRC/size mismatch" },
    CaseSpec { id: "size-mismatch", body: "[{\"Crc\":3548996088,\"FileName\":\"layer.bundle\",\"ModPath\":\"SPT_Runtime/user/mods/LayerProbe/bundles/layer.bundle\",\"Size\":16}]", sha256: "f77c1183c402db40ba6125737fd514ce39af7c7a90f921048feafce66fa195ac", size: 122, stage: "source_verification", context: "bundle CRC/size mismatch" },
    CaseSpec { id: "missing-source", body: "[{\"Crc\":3548996088,\"FileName\":\"layer.bundle\",\"ModPath\":\"SPT_Runtime/user/mods/Absent/bundles/layer.bundle\",\"Size\":15}]", sha256: "e08454ebd43b24486761642a17d683c7e76ada0d258c598357b76087acb019fa", size: 118, stage: "source_verification", context: "missing published source" },
    CaseSpec { id: "duplicate-effective-identity", body: "[{\"Crc\":3548996088,\"FileName\":\"layer.bundle\",\"ModPath\":\"SPT_Runtime/user/mods/LayerProbe/bundles/layer.bundle\",\"Size\":15},{\"Crc\":3548996088,\"FileName\":\"layer.bundle\",\"ModPath\":\"SPT_Runtime/user/mods/LayerProbe/bundles/layer.bundle\",\"Size\":15}]", sha256: "fe98da02b45912cb649d3a1fd7e5c4b9734ac61f21f0d03912394a0e617951b9", size: 243, stage: "inventory_semantics", context: "duplicate or conflicting bundle inventory" },
    CaseSpec { id: "conflicting-destination", body: "[{\"Crc\":3548996088,\"FileName\":\"layer.bundle\",\"ModPath\":\"SPT_Runtime/user/mods/LayerProbe/bundles/layer.bundle\",\"Size\":15},{\"Crc\":3548996088,\"FileName\":\"layer.bundle\",\"ModPath\":\"SPT_Runtime/user/mods/Other/bundles/layer.bundle\",\"Size\":15}]", sha256: "b5f6f2ac74064ea43b0c2e0d2085bc4d4e783253c8a5a218e455843994ab29c6", size: 238, stage: "inventory_semantics", context: "duplicate or conflicting bundle inventory" },
    CaseSpec { id: "duplicate-source-different-destination", body: "[{\"Crc\":3548996088,\"FileName\":\"layer.bundle\",\"ModPath\":\"SPT_Runtime/user/mods/LayerProbe/bundles/layer.bundle\",\"Size\":15},{\"Crc\":3548996089,\"FileName\":\"layer.bundle\",\"ModPath\":\"SPT_Runtime/user/mods/LayerProbe/bundles/layer.bundle\",\"Size\":15}]", sha256: "97fda8365c4d147a62fcc459cd955bb976696f7f50d62fdbe8df1178c0edb500", size: 243, stage: "inventory_semantics", context: "duplicate or conflicting bundle inventory" },
    CaseSpec { id: "malformed-truncated", body: "[{\"Crc\":3548996088,\"FileName\":\"layer.bundle\",\"ModPath\":\"SPT_Runtime/user/mods/LayerProbe/bundles/layer.bundle\",\"Size\":15}", sha256: "1ae2e38c38192f60fe20abc7d05ea9422a90e3ae17d54623fb311aec4895fee3", size: 121, stage: "typed_decode", context: "invalid SPT bundle manifest" },
    CaseSpec { id: "malformed-trailing-data", body: "[{\"Crc\":3548996088,\"FileName\":\"layer.bundle\",\"ModPath\":\"SPT_Runtime/user/mods/LayerProbe/bundles/layer.bundle\",\"Size\":15}] trailing", sha256: "cceffd581e80fc6c5b0e4065d438bb569d620b94075d76310d2a78d7fd56903c", size: 131, stage: "typed_decode", context: "invalid SPT bundle manifest" },
    CaseSpec { id: "root-object-not-array", body: "{\"Crc\":3548996088,\"FileName\":\"layer.bundle\",\"ModPath\":\"SPT_Runtime/user/mods/LayerProbe/bundles/layer.bundle\",\"Size\":15}", sha256: "be01b130cbd788a2453f6321d661ee5a4c237195d090025f01c86871cb6d3dff", size: 120, stage: "typed_decode", context: "invalid SPT bundle manifest" },
    CaseSpec { id: "late-missing-size-after-valid", body: "[{\"Crc\":3548996088,\"FileName\":\"layer.bundle\",\"ModPath\":\"SPT_Runtime/user/mods/LayerProbe/bundles/layer.bundle\",\"Size\":15},{\"Crc\":3548996088,\"FileName\":\"layer.bundle\",\"ModPath\":\"SPT_Runtime/user/mods/LayerProbe/bundles/layer.bundle\"}]", sha256: "5c8fd4b2015c5563c9c186f4b030b0060c9555751106289830c6f064788213ae", size: 233, stage: "typed_decode", context: "invalid SPT bundle manifest" },
    CaseSpec { id: "duplicate-size-key", body: "[{\"Crc\":3548996088,\"FileName\":\"layer.bundle\",\"ModPath\":\"SPT_Runtime/user/mods/LayerProbe/bundles/layer.bundle\",\"Size\":15,\"Size\":15}]", sha256: "bda3a88ea2561e2b3be64076a3c0d74d8dfc6d7f436d3e72ea631810e9321e83", size: 132, stage: "typed_decode", context: "invalid SPT bundle manifest" },
    CaseSpec { id: "unused-metadata-positive", body: "[{\"Crc\":3548996088,\"FileName\":\"layer.bundle\",\"ModPath\":\"SPT_Runtime/user/mods/LayerProbe/bundles/layer.bundle\",\"Size\":15,\"UnusedMetadata\":{\"description\":\"ignored upstream metadata\"}}]", sha256: "ea1a6b04e4cf1369c6dbcbfbce4a3bc938e96fef34a487b8ad2db810aa86f67e", size: 183, stage: "control", context: "" },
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
