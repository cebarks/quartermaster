//! Service-level fleet regressions; only the disposable engine/Fika boundaries are doubled.
#[path = "b1_fleet/middle_success.rs"]
mod middle_success;

use super::{certification_fixture, B1Publication};
use crate::{
    client::{
        converge::{restart_running_clients, ConvergeContext},
        ntsync::DeviceId,
        ClientHealth, ClientState, ContainerStatus,
    },
    config::{Config, HeadlessClientDef, HeadlessConfig, RestartPolicy},
    container::{CreateContainerOpts, OverlayMount, VolumeMount},
    headless::{
        b1::{self, binding, mount, switch},
        operations::OperationStatus,
        service::{GracefulResult, LifecycleAction},
        HeadlessService,
    },
};
use std::{
    collections::HashMap,
    fs,
    path::Path,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::Duration,
};
use wiremock::{
    matchers::{method, path_regex},
    Mock, Request, ResponseTemplate,
};

struct EngineClient {
    id: String,
    running: Arc<AtomicBool>,
    renamed: Arc<AtomicBool>,
    fail_delete: Arc<AtomicBool>,
    lose_delete_response: Arc<AtomicBool>,
    removed: Arc<AtomicBool>,
    inspect_unavailable: Arc<AtomicBool>,
    stale_ntsync: Arc<AtomicBool>,
    pins_at_delete: Arc<parking_lot::Mutex<Vec<Option<String>>>>,
}

struct Fleet {
    publication: B1Publication,
    service: HeadlessService,
    clients: Vec<EngineClient>,
}

impl Drop for Fleet {
    fn drop(&mut self) {
        mount::disable_synthetic(&self.publication.dirs);
    }
}

impl Fleet {
    async fn new(count: u32) -> Self {
        let f = certification_fixture().await;
        let d = &f.dirs;
        for name in ["Core", "Headless"] {
            f.write(
                &format!("BepInEx/plugins/Fika/Fika.{name}.dll"),
                name.as_bytes(),
            );
        }
        fs::create_dir_all(&d.headless_base).unwrap();
        mount::enable_synthetic(d).unwrap();
        let config = Config {
            server_container: Some("configured-server".into()),
            server_host: Some("127.0.0.1".into()),
            server_port: Some(f.https.port),
            headless: Some(HeadlessConfig {
                immutable_generations: true,
                restart_policy: RestartPolicy::Manual,
                clients: (1..=count)
                    .map(|index| HeadlessClientDef {
                        image: Some(format!("local:client-{index}")),
                        ..Default::default()
                    })
                    .collect(),
                ..Default::default()
            }),
            ..Default::default()
        };
        config.save(&d.config_path()).unwrap();
        let ctx = b1::Context {
            dirs: d,
            manager: &f.manager,
            db: &f.db,
            spt: &f.spt,
            config: &config,
        };
        let mut clients = Vec::new();
        let mut states = Vec::new();
        for index in 1..=count {
            // Deliberately not profile-directory order: survivor identity must
            // come from the bound assignment, never a fresh first-N selection.
            let profile = format!("profile-{}", 4 - index);
            let profiles = d.spt_server.join("SPT_Runtime/user/profiles");
            fs::create_dir_all(&profiles).unwrap();
            fs::write(
                profiles.join(format!("{profile}.json")),
                serde_json::to_vec(&serde_json::json!({
                    "info": {"id": profile, "username": format!("headless_{index}")}
                }))
                .unwrap(),
            )
            .unwrap();
            let name = crate::client::converge::client_container_name(index);
            let id = format!("{index:064x}");
            let mut view = b1::View::new(index);
            let mut opts = CreateContainerOpts {
                name: name.clone(),
                image: format!("local:client-{index}"),
                env: vec![("PROFILE_ID".into(), profile.clone())],
                volumes: vec![],
                overlay_mounts: vec![OverlayMount {
                    lower_dir: d.headless_base.clone(),
                    upper_dir: d.headless_upper(index),
                    work_dir: d.headless_work(index),
                }],
                ports: vec![],
                labels: vec![],
                user: None,
                healthcheck: None,
                devices: vec![],
                security_opt: vec![],
                cpuset_cpus: None,
                cpuset_mems: None,
                network_mode: None,
            };
            binding::reserve(d, &d.headless_base, &mut view, &mut opts).unwrap();
            let binds = opts
                .volumes
                .iter()
                .map(VolumeMount::to_bind_string)
                .collect::<Vec<_>>();
            let labels = opts.all_labels().into_iter().collect::<HashMap<_, _>>();
            let running = Arc::new(AtomicBool::new(false));
            let started = Arc::new(AtomicBool::new(false));
            let removed = Arc::new(AtomicBool::new(false));
            let renamed = Arc::new(AtomicBool::new(false));
            let inspect_renamed = renamed.clone();
            let inspect_running = running.clone();
            let inspect_started = started.clone();
            let inspect_removed = removed.clone();
            let inspect_unavailable = Arc::new(AtomicBool::new(false));
            let reject_inspect = inspect_unavailable.clone();
            let stale_ntsync = Arc::new(AtomicBool::new(false));
            let inspect_stale_ntsync = stale_ntsync.clone();
            let inspect_id = id.clone();
            let inspect_name = format!("/{name}");
            let image = opts.image.clone();
            let env = vec![format!("PROFILE_ID={profile}")];
            Mock::given(method("GET"))
                .and(path_regex(format!("/containers/{id}/json$")))
                .respond_with(move |_: &Request| {
                    if reject_inspect.load(Ordering::SeqCst) {
                        return ResponseTemplate::new(503);
                    }
                    if inspect_removed.load(Ordering::SeqCst) {
                        return ResponseTemplate::new(404).set_body_json(serde_json::json!({"message":"No such container"}));
                    }
                    let live = inspect_running.load(Ordering::SeqCst);
                    let was_started = inspect_started.load(Ordering::SeqCst);
                    let mut host_config = serde_json::json!({"Binds": binds});
                    if inspect_stale_ntsync.load(Ordering::SeqCst) {
                        host_config["Devices"] = serde_json::json!([{
                            "PathOnHost": "/dev/zero",
                            "PathInContainer": "/dev/ntsync",
                            "CgroupPermissions": "rwm"
                        }]);
                    }
                    ResponseTemplate::new(200).set_body_json(serde_json::json!({
                        "Id": inspect_id, "Name": if inspect_renamed.load(Ordering::SeqCst) {"/retained-original-client"} else {inspect_name.as_str()},
                        "Config": {"Image": image, "Labels": labels, "Env": env},
                        "HostConfig": host_config,
                        "State": {"Status": if live {"running"} else if was_started {"exited"} else {"created"},
                            "Running": live, "Paused": false, "Restarting": false,
                            "StartedAt": if was_started {"2026-12-17T10:00:00Z"} else {"0001-01-01T00:00:00Z"}}
                    }))
                })
                .mount(&f._docker).await;
            let start_running = running.clone();
            let start_seen = started.clone();
            Mock::given(method("POST"))
                .and(path_regex(format!("/containers/{id}/start$")))
                .respond_with(move |_: &Request| {
                    start_seen.store(true, Ordering::SeqCst);
                    start_running.store(true, Ordering::SeqCst);
                    ResponseTemplate::new(204)
                })
                .mount(&f._docker)
                .await;
            let stop_running = running.clone();
            Mock::given(method("POST"))
                .and(path_regex(format!("/containers/{id}/stop$")))
                .respond_with(move |_: &Request| {
                    stop_running.store(false, Ordering::SeqCst);
                    ResponseTemplate::new(204)
                })
                .mount(&f._docker)
                .await;
            let fail_delete = Arc::new(AtomicBool::new(false));
            let reject_delete = fail_delete.clone();
            let lose_delete_response = Arc::new(AtomicBool::new(false));
            let lost_response = lose_delete_response.clone();
            let delete_removed = removed.clone();
            let pins_at_delete = Arc::new(parking_lot::Mutex::new(Vec::new()));
            let observed_pins = pins_at_delete.clone();
            let config_at_delete = d.config_path();
            Mock::given(method("DELETE"))
                .and(path_regex(format!("/containers/{id}$")))
                .respond_with(move |_: &Request| {
                    *observed_pins.lock() = Config::load(&config_at_delete)
                        .unwrap()
                        .headless
                        .unwrap()
                        .clients
                        .into_iter()
                        .map(|client| client.profile_id)
                        .collect();
                    if reject_delete.load(Ordering::SeqCst) {
                        return ResponseTemplate::new(503);
                    }
                    delete_removed.store(true, Ordering::SeqCst);
                    // The engine committed DELETE, but its success response was lost.
                    ResponseTemplate::new(if lost_response.load(Ordering::SeqCst) {
                        503
                    } else {
                        204
                    })
                })
                .mount(&f._docker)
                .await;
            binding::seal(ctx, &mut view, &id).await.unwrap();
            // This is the durable assignment written by completed bootstrap.
            view.roots["profile_id"] = serde_json::json!(profile);
            b1::save_view(d, &view).unwrap();
            switch::prepare(ctx, index).await.unwrap();
            let private = b1::upper(d, index).join("BepInEx/config/operator.cfg");
            fs::create_dir_all(private.parent().unwrap()).unwrap();
            fs::write(private, format!("settings for client {index}")).unwrap();
            fs::write(
                d.headless_wine_prefix(index).join("operator.reg"),
                format!("wine for client {index}"),
            )
            .unwrap();
            clients.push(EngineClient {
                id,
                running,
                renamed,
                fail_delete,
                lose_delete_response,
                removed,
                inspect_unavailable,
                stale_ntsync,
                pins_at_delete,
            });
            states.push(ClientState {
                index,
                container_name: name,
                container_status: ContainerStatus::Stopped,
                fika_status: Some(crate::spt::headless::EHeadlessStatus::Ready),
                players: vec![],
                cpu_percent: None,
                memory_mb: None,
                restart_count: 0,
                last_restart: None,
                health: ClientHealth::Down,
                restarting: false,
                consecutive_failures: 0,
                first_seen: chrono::Utc::now(),
                manually_stopped: false,
                profile_id: Some(profile),
                prev_fika_status: None,
            });
        }
        // Retirement and config persistence are real. Bound subsequent external
        // convergence before image pulls/server restarts or a new bootstrap.
        Mock::given(method("GET"))
            .and(path_regex(r"/version$"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"Version":"3.0.0"})),
            )
            .mount(&f._docker)
            .await;
        let (events, _) = tokio::sync::broadcast::channel(8);
        let service = HeadlessService::new(
            f.manager.clone(),
            Arc::new(parking_lot::RwLock::new(config)),
            d.config_path(),
            Default::default(),
            Arc::new(d.clone()),
            f.db.clone(),
            Default::default(),
            Arc::new(tokio::sync::RwLock::new(states)),
            None,
            Default::default(),
            crate::forge::client::ForgeClient::with_base_url(f._docker.uri()).unwrap(),
            events,
        );
        Self {
            publication: f,
            service,
            clients,
        }
    }

    async fn delete_to_rebuild_boundary(&self, index: u32) {
        let op = self.service.delete(index, false).await.unwrap();
        let status = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                match self.service.operations().poll(op.0) {
                    Some(OperationStatus::Running) | None => tokio::task::yield_now().await,
                    Some(status) => break status,
                }
            }
        })
        .await
        .expect("delete did not reach its terminal rebuild boundary");
        assert!(
            matches!(status, OperationStatus::Failed { .. }),
            "unexpected convergence: {status:?}"
        );
        let saved = Config::load(&self.publication.dirs.config_path()).unwrap();
        assert_eq!(
            saved.headless.unwrap().client_count(),
            self.clients.len() as u32 - 1,
            "fixture failed before retirement/config persistence: {status:?}"
        );
    }
}

async fn fleet_with_stale_ntsync() -> (Fleet, usize) {
    let f = Fleet::new(1).await;
    {
        let mut config = f.service.config.write();
        let headless = config.headless.as_mut().unwrap();
        headless.ntsync = true;
        headless.restart_policy = RestartPolicy::Auto;
        config.save(&f.publication.dirs.config_path()).unwrap();
    }
    f.service
        .client_lifecycle(1, LifecycleAction::Start)
        .await
        .unwrap();
    assert!(f.clients[0].running.load(Ordering::SeqCst));
    f.clients[0].stale_ntsync.store(true, Ordering::SeqCst);
    let offset = f
        .publication
        ._docker
        .received_requests()
        .await
        .unwrap()
        .len();
    (f, offset)
}

async fn assert_stale_ntsync_refusal(
    f: &Fleet,
    offset: usize,
    result: Result<impl std::fmt::Debug, impl std::fmt::Display>,
) {
    let client = &f.clients[0];
    let exact_inspect = format!("/containers/{}/json", client.id);
    let requests = f.publication._docker.received_requests().await.unwrap();
    let requests = &requests[offset..];
    assert!(
        requests.iter().any(|request| {
            request.method.as_str() == "GET" && request.url.path().ends_with(exact_inspect.as_str())
        }),
        "did not inspect the sealed ID"
    );
    let mutations = requests
        .iter()
        .filter(|request| request.method.as_str() != "GET")
        .map(|request| (request.method.as_str(), request.url.path()))
        .collect::<Vec<_>>();
    assert!(
        mutations.is_empty(),
        "stale mapping caused engine mutations: {mutations:?}"
    );
    assert!(client.running.load(Ordering::SeqCst));
    let error = result.expect_err("stale NTSync mapping must block restart");
    assert!(
        error.to_string().contains("stale NTSync mapping"),
        "{error}"
    );
}

#[tokio::test]
async fn b1_scale_up_reconnect_refuses_stale_ntsync_before_stop() {
    let (f, offset) = fleet_with_stale_ntsync().await;
    let p = &f.publication;
    let config = f.service.config.read().clone();
    let forge = crate::forge::client::ForgeClient::with_base_url(p._docker.uri()).unwrap();
    let converging = Arc::new(AtomicBool::new(true));
    let ctx = ConvergeContext {
        container_mgr: &p.manager,
        headless_config: config.headless.as_ref().unwrap(),
        config: &config,
        dirs: &p.dirs,
        spt_client: &p.spt,
        forge: &forge,
        converging: &converging,
        db: &p.db,
        client_states: None,
    };
    let guard = crate::headless::exclusions::test_support::preparation_guard(&p.dirs, 1).unwrap();
    let guards = [guard];
    let reconnect = || {
        binding::TEST_LIVE_NTSYNC.scope(
            DeviceId::of(Path::new("/dev/null")).unwrap(),
            restart_running_clients(&ctx, 1, &guards),
        )
    };
    assert_stale_ntsync_refusal(&f, offset, reconnect().await).await;

    f.clients[0].running.store(false, Ordering::SeqCst);
    reconnect().await.expect("skip an already stopped client");
    assert!(!f.clients[0].running.load(Ordering::SeqCst));
}

#[tokio::test]
async fn b1_graceful_auto_restart_refuses_stale_ntsync_before_fika_shutdown() {
    let (mut f, offset) = fleet_with_stale_ntsync().await;
    let fika = wiremock::MockServer::start().await;
    let running = f.clients[0].running.clone();
    Mock::given(method("POST"))
        .and(path_regex(r"/fika/api/restartheadless$"))
        .respond_with(move |_: &Request| {
            running.store(false, Ordering::SeqCst);
            ResponseTemplate::new(200)
        })
        .mount(&fika)
        .await;
    f.service.fika_client = Some(Arc::new(
        crate::fika::client::FikaClient::new(&fika.uri(), "fixture".into()).unwrap(),
    ));
    let result = binding::TEST_LIVE_NTSYNC
        .scope(
            DeviceId::of(Path::new("/dev/null")).unwrap(),
            f.service.graceful_restart(1),
        )
        .await;
    assert!(
        fika.received_requests().await.unwrap().is_empty(),
        "stale mapping reached Fika instead of refusing shutdown: {result:?}"
    );
    assert_stale_ntsync_refusal(&f, offset, result).await;

    f.service
        .config
        .write()
        .headless
        .as_mut()
        .unwrap()
        .restart_policy = RestartPolicy::Manual;
    let shutdown = binding::TEST_LIVE_NTSYNC.scope(
        DeviceId::of(Path::new("/dev/null")).unwrap(),
        f.service.graceful_restart(1),
    );
    assert!(matches!(shutdown.await, Ok(GracefulResult::Exited)));
    assert_eq!(fika.received_requests().await.unwrap().len(), 1);
    assert!(!f.clients[0].running.load(Ordering::SeqCst));
}

#[tokio::test]
async fn b1_ordinary_restart_refuses_stale_ntsync_before_stop() {
    let (f, offset) = fleet_with_stale_ntsync().await;
    let result = binding::TEST_LIVE_NTSYNC
        .scope(
            DeviceId::of(Path::new("/dev/null")).unwrap(),
            f.service.client_lifecycle(1, LifecycleAction::Restart),
        )
        .await;
    assert_stale_ntsync_refusal(&f, offset, result).await;
}

// These tests catch retries that require a still-present sealed container after
// DELETE committed, or that accept absence without the exact retirement proof.
#[tokio::test]
async fn b1_review_retirement_converge_finishes_after_committed_delete_lost_response() {
    exercise_retirement_retry(false).await;
}

#[tokio::test]
async fn b1_review_retirement_converge_finishes_after_overlay_rename_before_client_rename() {
    exercise_retirement_retry(true).await;
}

async fn interrupted_retirement() -> (Fleet, b1::View) {
    let f = Fleet::new(1).await;
    let expected = b1::read_view(&f.publication.dirs, 1).unwrap().unwrap();
    f.clients[0]
        .lose_delete_response
        .store(true, Ordering::SeqCst);
    let op = f.service.delete(1, false).await.unwrap();
    let status = retirement_operation_status(&f.service, op).await;
    assert!(
        matches!(status, OperationStatus::Failed { .. }),
        "lost DELETE response was not surfaced: {status:?}"
    );
    assert!(
        f.clients[0].removed.load(Ordering::SeqCst),
        "fixture did not commit exact engine DELETE"
    );
    let absent = f
        .publication
        .manager
        .inspect(&f.clients[0].id)
        .await
        .unwrap_err();
    assert!(
        absent.chain().any(|cause| matches!(
            cause.downcast_ref::<bollard::errors::Error>(),
            Some(bollard::errors::Error::DockerResponseServerError {
                status_code: 404,
                ..
            })
        )),
        "the exact deleted ID did not become absent: {absent:#}"
    );
    let mut unmounted = expected.clone();
    unmounted.mount = None;
    assert_eq!(
        b1::read_view(&f.publication.dirs, 1).unwrap(),
        Some(unmounted.clone())
    );
    let receipt = b1::policy(&f.publication.dirs)
        .join("retired")
        .join(&expected.instance)
        .join("retiring.json");
    assert_eq!(
        b1::read_json::<b1::View>(&receipt).unwrap(),
        Some(unmounted)
    );
    assert!(crate::headless::service::b1_retirement_pending(&f.publication.dirs).unwrap());
    (f, expected)
}

#[tokio::test]
async fn b1_review_image_edit_preserves_interrupted_retirement_for_retry() {
    let (f, expected) = interrupted_retirement().await;
    let d = &f.publication.dirs;
    let config_path = d.config_path();
    let plan_path = b1::policy(d).join("retirement-operation.json");
    let receipt_path = b1::policy(d)
        .join("retired")
        .join(&expected.instance)
        .join("retiring.json");
    let view_path = b1::client_dir(d, 1).join("view.json");
    let config_before = fs::read(&config_path).unwrap();
    let plan_before = fs::read(&plan_path).unwrap();
    let receipt_before = fs::read(&receipt_path).unwrap();
    let view_before = fs::read(&view_path).unwrap();
    let handle_before = f.service.config.read().clone();

    let result = f
        .service
        .set_image(1, Some("local:review-image".into()))
        .await;

    assert!(
        result.is_err(),
        "set_image bypassed the pending retirement guard"
    );
    assert_eq!(fs::read(&config_path).unwrap(), config_before);
    assert_eq!(*f.service.config.read(), handle_before);
    assert_eq!(fs::read(&plan_path).unwrap(), plan_before);
    assert_eq!(fs::read(&receipt_path).unwrap(), receipt_before);
    assert_eq!(fs::read(&view_path).unwrap(), view_before);

    Mock::given(method("GET"))
        .and(path_regex(r"/version$"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(serde_json::json!({"Version":"5.0.0"})),
        )
        .with_priority(1)
        .mount(&f.publication._docker)
        .await;
    Mock::given(method("GET"))
        .and(path_regex(r"/images/.+/json$"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({})))
        .mount(&f.publication._docker)
        .await;
    Mock::given(method("GET"))
        .and(path_regex(r"/containers/json$"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
        .mount(&f.publication._docker)
        .await;

    let resumed = retirement_resumed_service(&f);
    let op = resumed.converge().await.unwrap();
    let status = retirement_operation_status(&resumed, op).await;
    assert!(
        matches!(status, OperationStatus::Completed),
        "retry did not finish the preserved retirement: {status:?}"
    );
    assert!(!crate::headless::service::b1_retirement_pending(d).unwrap());
    assert_eq!(
        Config::load(&config_path)
            .unwrap()
            .headless
            .unwrap()
            .client_count(),
        0
    );
}

fn retirement_resumed_service(f: &Fleet) -> HeadlessService {
    let d = &f.publication.dirs;
    let (events, _) = tokio::sync::broadcast::channel(8);
    HeadlessService::new(
        f.publication.manager.clone(),
        Arc::new(parking_lot::RwLock::new(
            Config::load(&d.config_path()).unwrap(),
        )),
        d.config_path(),
        Default::default(),
        Arc::new(d.clone()),
        f.publication.db.clone(),
        Default::default(),
        Default::default(),
        None,
        Default::default(),
        crate::forge::client::ForgeClient::with_base_url(f.publication._docker.uri()).unwrap(),
        events,
    )
}

async fn retirement_operation_status(
    service: &HeadlessService,
    op: crate::headless::OperationId,
) -> OperationStatus {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            match service.operations().poll(op.0) {
                Some(OperationStatus::Running) | None => tokio::task::yield_now().await,
                Some(status) => break status,
            }
        }
    })
    .await
    .expect("retirement did not reach a terminal service outcome")
}

async fn exercise_retirement_retry(after_overlay_rename: bool) {
    use std::os::unix::fs::MetadataExt;
    let (f, mut expected) = interrupted_retirement().await;
    let d = &f.publication.dirs;
    expected.mount = None;
    let archive = b1::policy(d).join("retired").join(&expected.instance);
    let saved = d
        .overlays
        .join("headless")
        .join(format!("retired-{}", expected.instance));
    let upper = fs::metadata(b1::upper(d, 1)).unwrap();
    let wine = fs::metadata(d.headless_wine_prefix(1)).unwrap();
    let private = fs::read(b1::upper(d, 1).join("BepInEx/config/operator.cfg")).unwrap();
    let registry = fs::read(d.headless_wine_prefix(1).join("operator.reg")).unwrap();
    if after_overlay_rename {
        // Model the crash boundary under the same T -> P ownership order.
        let _transition = crate::server_transition::acquire(d).await.unwrap();
        let _policy = crate::headless::exclusions::lifecycle::acquire(d, 1).unwrap();
        fs::remove_dir(d.headless_runtime(1)).unwrap();
        fs::rename(d.headless_overlay(1), &saved).unwrap();
    }
    // A replacement at the mutable name is not evidence about the sealed ID.
    Mock::given(method("GET"))
        .and(path_regex(r"/containers/fika-headless-1/json$"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "Id": "f".repeat(64), "Name": "/fika-headless-1",
            "State": {"Status": "running", "Running": true}
        })))
        .mount(&f.publication._docker)
        .await;
    // Retiring the last client reaches a real successful zero-client converge:
    // no discovery, no engine Create, no native mounts, and no bootstrap bypass.
    Mock::given(method("GET"))
        .and(path_regex(r"/version$"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(serde_json::json!({"Version":"5.0.0"})),
        )
        .with_priority(1)
        .mount(&f.publication._docker)
        .await;
    Mock::given(method("GET"))
        .and(path_regex(r"/images/.+/json$"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({})))
        .mount(&f.publication._docker)
        .await;
    Mock::given(method("GET"))
        .and(path_regex(r"/containers/json$"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
        .mount(&f.publication._docker)
        .await;
    let resumed = retirement_resumed_service(&f);
    let offset = f
        .publication
        ._docker
        .received_requests()
        .await
        .unwrap()
        .len();
    let op = resumed.converge().await.unwrap();
    let status = retirement_operation_status(&resumed, op).await;
    assert!(
        matches!(status, OperationStatus::Completed),
        "retry did not finish committed per-instance retirement: {status:?}"
    );
    assert_eq!(
        b1::read_json::<b1::View>(&archive.join("client/view.json")).unwrap(),
        Some(expected)
    );
    assert!(b1::read_view(d, 1).unwrap().is_none());
    assert!(!d.headless_overlay(1).exists());
    assert!(!d.headless_runtime(1).exists());
    assert!(!crate::headless::service::b1_retirement_pending(d).unwrap());
    assert_eq!(
        Config::load(&d.config_path())
            .unwrap()
            .headless
            .unwrap()
            .client_count(),
        0
    );
    assert_eq!(
        resumed
            .config
            .read()
            .headless
            .as_ref()
            .unwrap()
            .client_count(),
        0
    );
    let archived_upper = fs::metadata(saved.join("b1/upper")).unwrap();
    let archived_wine = fs::metadata(saved.join("wine-prefix")).unwrap();
    assert_eq!(
        (archived_upper.dev(), archived_upper.ino()),
        (upper.dev(), upper.ino())
    );
    assert_eq!(
        (archived_wine.dev(), archived_wine.ino()),
        (wine.dev(), wine.ino())
    );
    assert_eq!(
        fs::read(saved.join("b1/upper/BepInEx/config/operator.cfg")).unwrap(),
        private
    );
    assert_eq!(
        fs::read(saved.join("wine-prefix/operator.reg")).unwrap(),
        registry
    );
    let requests = f.publication._docker.received_requests().await.unwrap();
    let exact = format!("/containers/{}/json", f.clients[0].id);
    assert!(
        requests[offset..]
            .iter()
            .any(|r| r.url.path().ends_with(exact.as_str())),
        "retry never proved exact-ID absence"
    );
    assert!(
        requests[offset..].iter().all(|r| r.method.as_str() == "GET"
            && !r.url.path().ends_with("/containers/fika-headless-1/json")),
        "retry redispatched a committed DELETE or inferred ownership from a mutable name"
    );
}

#[tokio::test]
async fn b1_review_retirement_retry_refuses_missing_foreign_or_unprovable_evidence() {
    use std::os::unix::fs::MetadataExt;
    for case in [
        "missing-receipt",
        "foreign-receipt",
        "inspect-unavailable",
        "replaced-private-root",
    ] {
        let (f, expected) = interrupted_retirement().await;
        let d = &f.publication.dirs;
        let archive = b1::policy(d).join("retired").join(&expected.instance);
        let receipt = archive.join("retiring.json");
        let _transition = crate::server_transition::acquire(d).await.unwrap();
        let _policy = crate::headless::exclusions::lifecycle::acquire(d, 1).unwrap();
        match case {
            "missing-receipt" => fs::remove_file(&receipt).unwrap(),
            "foreign-receipt" => {
                let mut foreign = expected.clone();
                foreign.mount = None;
                foreign.instance = "e".repeat(32);
                b1::write_json(&receipt, &foreign).unwrap();
            }
            "inspect-unavailable" => f.clients[0]
                .inspect_unavailable
                .store(true, Ordering::SeqCst),
            "replaced-private-root" => {
                fs::rename(
                    b1::upper(d, 1),
                    d.headless_overlay(1).join("original-upper"),
                )
                .unwrap();
                fs::create_dir(b1::upper(d, 1)).unwrap();
                fs::write(
                    b1::upper(d, 1).join("foreign-private"),
                    b"not owned by this instance",
                )
                .unwrap();
            }
            _ => unreachable!(),
        }
        drop(_policy);
        drop(_transition);
        let config_before = fs::read(d.config_path()).unwrap();
        let view_before = fs::read(b1::client_dir(d, 1).join("view.json")).unwrap();
        let receipt_before = fs::read(&receipt).ok();
        let plan = b1::policy(d).join("retirement-operation.json");
        let plan_before = fs::read(&plan).unwrap();
        let upper = fs::metadata(b1::upper(d, 1)).unwrap();
        let wine_before = fs::read(d.headless_wine_prefix(1).join("operator.reg")).unwrap();
        let resumed = retirement_resumed_service(&f);
        let offset = f
            .publication
            ._docker
            .received_requests()
            .await
            .unwrap()
            .len();
        let op = resumed.converge().await.unwrap();
        let status = retirement_operation_status(&resumed, op).await;
        assert!(
            matches!(status, OperationStatus::Failed { .. }),
            "{case} authorized retirement: {status:?}"
        );
        assert_eq!(
            fs::read(d.config_path()).unwrap(),
            config_before,
            "{case}: config changed"
        );
        assert_eq!(
            fs::read(b1::client_dir(d, 1).join("view.json")).unwrap(),
            view_before,
            "{case}: live receipt changed"
        );
        assert_eq!(
            fs::read(&receipt).ok(),
            receipt_before,
            "{case}: evidence changed"
        );
        assert_eq!(
            fs::read(plan).unwrap(),
            plan_before,
            "{case}: operation receipt changed"
        );
        let after = fs::metadata(b1::upper(d, 1)).unwrap();
        assert_eq!(
            (after.dev(), after.ino()),
            (upper.dev(), upper.ino()),
            "{case}: private root replaced"
        );
        assert_eq!(
            fs::read(d.headless_wine_prefix(1).join("operator.reg")).unwrap(),
            wine_before
        );
        assert!(
            !archive.join("client").exists(),
            "{case}: client was archived without exact proof"
        );
        let requests = f.publication._docker.received_requests().await.unwrap();
        assert!(
            requests[offset..]
                .iter()
                .all(|r| r.method.as_str() == "GET"),
            "{case}: unsafe engine mutation"
        );
    }
}

#[tokio::test]
async fn b1_review_last_delete_preserves_lower_clients_and_private_roots() {
    exercise_delete_preservation(3, &[1, 2]).await;
}

#[tokio::test]
async fn b1_review_middle_delete_retires_only_suffix_and_preserves_lower_client() {
    exercise_delete_preservation(2, &[1]).await;
}

async fn exercise_delete_preservation(deleted: u32, preserved: &[u32]) {
    use std::os::unix::fs::MetadataExt;
    let f = Fleet::new(3).await;
    let d = &f.publication.dirs;
    for index in 1..=3 {
        f.service
            .client_lifecycle(index, LifecycleAction::Start)
            .await
            .unwrap();
    }
    let mut before = Vec::new();
    for &index in preserved {
        let view = b1::read_view(d, index).unwrap().unwrap();
        before.push((
            index,
            view,
            fs::metadata(b1::upper(d, index)).unwrap().ino(),
            fs::read(b1::upper(d, index).join("BepInEx/config/operator.cfg")).unwrap(),
            fs::read(d.headless_wine_prefix(index).join("operator.reg")).unwrap(),
        ));
    }
    let retired = (deleted..=3)
        .map(|index| b1::read_view(d, index).unwrap().unwrap())
        .collect::<Vec<_>>();
    let request_offset = f
        .publication
        ._docker
        .received_requests()
        .await
        .unwrap()
        .len();
    f.delete_to_rebuild_boundary(deleted).await;
    for (index, view, inode, private, wine) in before {
        let after = b1::read_view(d, index).unwrap();
        assert_eq!(after.as_ref(), Some(&view), "deleting client {deleted} changed lower client {index}'s sealed view/profile/generation");
        assert!(
            f.clients[(index - 1) as usize]
                .running
                .load(Ordering::SeqCst),
            "lower client {index} was stopped"
        );
        assert_eq!(fs::metadata(b1::upper(d, index)).unwrap().ino(), inode);
        assert_eq!(
            fs::read(b1::upper(d, index).join("BepInEx/config/operator.cfg")).unwrap(),
            private
        );
        assert_eq!(
            fs::read(d.headless_wine_prefix(index).join("operator.reg")).unwrap(),
            wine
        );
    }
    for old in retired {
        assert!(
            !f.clients[(old.index - 1) as usize]
                .running
                .load(Ordering::SeqCst),
            "retired client is still running"
        );
        assert!(b1::read_view(d, old.index).unwrap().is_none());
        assert!(b1::policy(d)
            .join("retired")
            .join(&old.instance)
            .join("client/view.json")
            .exists());
        assert!(d
            .overlays
            .join("headless")
            .join(format!("retired-{}", old.instance))
            .join("wine-prefix/operator.reg")
            .exists());
    }
    let requests = f.publication._docker.received_requests().await.unwrap();
    let mutations = requests[request_offset..]
        .iter()
        .filter(|request| request.method.as_str() != "GET")
        .collect::<Vec<_>>();
    assert_eq!(
        mutations
            .iter()
            .filter(|request| request.method.as_str() == "DELETE")
            .count(),
        (4 - deleted) as usize
    );
    assert_eq!(
        mutations
            .iter()
            .filter(|request| request.url.path().ends_with("/stop"))
            .count(),
        (4 - deleted) as usize
    );
    for request in mutations {
        assert!(
            f.clients[(deleted - 1) as usize..]
                .iter()
                .any(|client| request.url.path().contains(client.id.as_str())),
            "delete mutated an unrelated identity: {}",
            request.url
        );
        if request.method.as_str() == "DELETE" {
            assert!(!request
                .url
                .query_pairs()
                .any(|(key, value)| key == "force" && value == "true"));
        }
    }
}

#[tokio::test]
async fn b1_review_middle_delete_persists_survivor_profile_ids_for_rebuild() {
    let f = Fleet::new(3).await;
    f.delete_to_rebuild_boundary(2).await;
    // Assert the durable consumer input, not an in-memory state list that still
    // contains old indices. Renumbered slot 2 must retain old client 3's profile.
    let saved: toml::Value =
        toml::from_str(&fs::read_to_string(f.publication.dirs.config_path()).unwrap()).unwrap();
    let clients = saved["headless"]["clients"].as_array().unwrap();
    let assignments = clients
        .iter()
        .map(|client| client.get("profile_id").and_then(toml::Value::as_str))
        .collect::<Vec<_>>();
    assert_eq!(assignments, vec![Some("profile-3"), Some("profile-1")],
        "delete lost the exact pre-retirement survivor assignments; a retry must not allocate first-N profiles");
    assert_eq!(clients[0]["image"].as_str(), Some("local:client-1"));
    assert_eq!(clients[1]["image"].as_str(), Some("local:client-3"));
}

#[tokio::test]
async fn b1_review_delete_retry_restores_pinned_plan_after_partial_retirement() {
    let f = Fleet::new(3).await;
    let before = b1::read_view(&f.publication.dirs, 1).unwrap().unwrap();
    f.clients[2].fail_delete.store(true, Ordering::SeqCst);
    let op = f.service.delete(2, false).await.unwrap();
    wait_for_operation(&f.service, op).await;
    assert!(b1::read_view(&f.publication.dirs, 2).unwrap().is_none());
    assert_eq!(
        f.clients[1]
            .pins_at_delete
            .lock()
            .iter()
            .map(|pin| pin.as_deref())
            .collect::<Vec<_>>(),
        vec![Some("profile-3"), Some("profile-2"), Some("profile-1")],
        "pins were not persisted before the first irreversible Delete"
    );
    let saved = Config::load(&f.publication.dirs.config_path()).unwrap();
    let profiles = saved
        .headless
        .as_ref()
        .unwrap()
        .clients
        .iter()
        .map(|c| c.profile_id.as_deref())
        .collect::<Vec<_>>();
    assert_eq!(
        profiles,
        vec![Some("profile-3"), Some("profile-2"), Some("profile-1")]
    );
    assert!(crate::headless::service::b1_retirement_pending(&f.publication.dirs).unwrap());
    // A new service consumes only persisted config and retirement receipts.
    let (events, _) = tokio::sync::broadcast::channel(8);
    let resumed = HeadlessService::new(
        f.publication.manager.clone(),
        Arc::new(parking_lot::RwLock::new(saved)),
        f.publication.dirs.config_path(),
        Default::default(),
        Arc::new(f.publication.dirs.clone()),
        f.publication.db.clone(),
        Default::default(),
        f.service.client_states(),
        None,
        Default::default(),
        crate::forge::client::ForgeClient::with_base_url(f.publication._docker.uri()).unwrap(),
        events,
    );
    f.clients[2].fail_delete.store(false, Ordering::SeqCst);
    let offset = f
        .publication
        ._docker
        .received_requests()
        .await
        .unwrap()
        .len();
    let op = resumed.converge().await.unwrap();
    wait_for_operation(&resumed, op).await;
    let saved = Config::load(&f.publication.dirs.config_path())
        .unwrap()
        .headless
        .unwrap();
    assert_eq!(
        saved
            .clients
            .iter()
            .map(|c| c.profile_id.as_deref())
            .collect::<Vec<_>>(),
        vec![Some("profile-3"), Some("profile-1")]
    );
    assert!(!crate::headless::service::b1_retirement_pending(&f.publication.dirs).unwrap());
    assert_eq!(
        b1::read_view(&f.publication.dirs, 1).unwrap().as_ref(),
        Some(&before)
    );
    let requests = f.publication._docker.received_requests().await.unwrap();
    assert!(
        requests[offset..]
            .iter()
            .filter(|r| r.method.as_str() != "GET")
            .all(|r| r.url.path().contains(f.clients[2].id.as_str())),
        "retry re-retired a completed or preserved client"
    );
}

async fn wait_for_operation(service: &HeadlessService, op: crate::headless::OperationId) {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            match service.operations().poll(op.0) {
                Some(OperationStatus::Failed { .. }) => break,
                Some(OperationStatus::Completed) => {
                    panic!("fixture must bound external convergence")
                }
                _ => tokio::task::yield_now().await,
            }
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn b1_review_rebuild_consumes_pins_without_restarting_prefix_or_reallocating_on_retry() {
    let f = Fleet::new(3).await;
    f.service
        .client_lifecycle(1, LifecycleAction::Start)
        .await
        .unwrap();
    f.delete_to_rebuild_boundary(2).await;
    let saved = Config::load(&f.publication.dirs.config_path()).unwrap();
    let headless = saved.headless.as_ref().unwrap();
    let before = b1::read_view(&f.publication.dirs, 1).unwrap().unwrap();
    Mock::given(method("POST"))
        .and(path_regex(r"/containers/create$"))
        .respond_with(ResponseTemplate::new(503))
        .mount(&f.publication._docker)
        .await;
    let offset = f
        .publication
        ._docker
        .received_requests()
        .await
        .unwrap()
        .len();
    let transition = crate::server_transition::acquire(&f.publication.dirs)
        .await
        .unwrap();
    let guards = crate::headless::exclusions::lifecycle::acquire_all(&f.publication.dirs)
        .unwrap()
        .into_iter()
        .enumerate()
        .map(|(i, policy)| {
            crate::headless::exclusions::PreparationGuard::from_held(
                &f.publication.dirs,
                i as u32 + 1,
                transition.clone(),
                policy,
            )
            .unwrap()
        })
        .collect::<Vec<_>>();
    let forge =
        crate::forge::client::ForgeClient::with_base_url(f.publication._docker.uri()).unwrap();
    let converging = Arc::new(AtomicBool::new(false));
    let ctx = crate::client::converge::ConvergeContext {
        container_mgr: &f.publication.manager,
        headless_config: headless,
        config: &saved,
        dirs: &f.publication.dirs,
        spt_client: &f.publication.spt,
        forge: &forge,
        converging: &converging,
        db: &f.publication.db,
        client_states: None,
    };
    // Missing, player, duplicate and stale live assignments must refuse rather
    // than selecting another available headless profile.
    for case in ["missing", "player", "duplicate", "stale"] {
        let mut bad = saved.clone();
        let profiles = f
            .publication
            .dirs
            .spt_server
            .join("SPT_Runtime/user/profiles");
        let profile_file = profiles.join("profile-1.json");
        let bytes = fs::read(&profile_file).unwrap();
        match case {
            "missing" => fs::remove_file(&profile_file).unwrap(),
            "player" => fs::write(
                &profile_file,
                br#"{"info":{"id":"profile-1","username":"human"}}"#,
            )
            .unwrap(),
            "duplicate" => {
                bad.headless.as_mut().unwrap().clients[1].profile_id = Some("profile-3".into())
            }
            "stale" => {
                bad.headless.as_mut().unwrap().clients[0].profile_id = Some("profile-2".into())
            }
            _ => unreachable!(),
        }
        let bad_ctx = crate::client::converge::ConvergeContext {
            config: &bad,
            headless_config: bad.headless.as_ref().unwrap(),
            client_states: ctx.client_states.clone(),
            ..ctx
        };
        assert!(
            crate::client::converge::ensure_clients(
                &bad_ctx,
                1,
                2,
                false,
                &crate::numa::NumaTopology::empty(),
                None,
                &guards
            )
            .await
            .is_err(),
            "{case} pin was accepted"
        );
        fs::write(&profile_file, bytes).unwrap();
    }
    assert!(
        f.publication._docker.received_requests().await.unwrap()[offset..]
            .iter()
            .all(|r| r.method.as_str() == "GET")
    );
    for _ in 0..2 {
        assert!(crate::client::converge::ensure_clients(
            &ctx,
            1,
            2,
            false,
            &crate::numa::NumaTopology::empty(),
            None,
            &guards
        )
        .await
        .is_err());
    }
    let requests = f.publication._docker.received_requests().await.unwrap();
    let mutations = requests[offset..]
        .iter()
        .filter(|r| r.method.as_str() != "GET")
        .collect::<Vec<_>>();
    assert_eq!(
        mutations.len(),
        1,
        "retry duplicated an unresolved Create or restarted existing clients/server"
    );
    assert!(mutations[0].url.path().ends_with("/containers/create"));
    let created: serde_json::Value = serde_json::from_slice(&mutations[0].body).unwrap();
    assert!(created["Env"]
        .as_array()
        .unwrap()
        .iter()
        .any(|env| env == "PROFILE_ID=profile-1"));
    assert_eq!(
        b1::read_view(&f.publication.dirs, 1).unwrap().as_ref(),
        Some(&before)
    );
    assert!(f.clients[0].running.load(Ordering::SeqCst));
    assert_eq!(
        Config::load(&f.publication.dirs.config_path())
            .unwrap()
            .headless
            .as_ref(),
        Some(headless)
    );
}

#[tokio::test]
async fn b1_review_graceful_auto_restart_refuses_view_changed_by_concurrent_stop() {
    let mut f = Fleet::new(1).await;
    f.service
        .client_lifecycle(1, LifecycleAction::Start)
        .await
        .unwrap();
    f.service
        .config
        .write()
        .headless
        .as_mut()
        .unwrap()
        .restart_policy = RestartPolicy::Auto;
    let fika = wiremock::MockServer::start().await;
    let dispatched = Arc::new(AtomicBool::new(false));
    let seen = dispatched.clone();
    let running = f.clients[0].running.clone();
    Mock::given(method("POST"))
        .and(path_regex(r"/fika/api/restartheadless$"))
        .respond_with(move |_: &Request| {
            running.store(false, Ordering::SeqCst);
            seen.store(true, Ordering::SeqCst);
            ResponseTemplate::new(200)
        })
        .mount(&fika)
        .await;
    Mock::given(method("GET"))
        .and(path_regex(r"/containers/fika-headless-1/json$"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({"State":{"Status":"exited","Running":false}})),
        )
        .mount(&f.publication._docker)
        .await;
    f.service.fika_client = Some(Arc::new(
        crate::fika::client::FikaClient::new(&fika.uri(), "fixture".into()).unwrap(),
    ));
    let offset = f
        .publication
        ._docker
        .received_requests()
        .await
        .unwrap()
        .len();
    let stop = async {
        tokio::time::timeout(Duration::from_secs(1), async {
            loop {
                if dispatched.load(Ordering::SeqCst)
                    && f.service
                        .client_lifecycle(1, LifecycleAction::Stop)
                        .await
                        .is_ok()
                {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
    };
    let (result, ()) = tokio::join!(
        tokio::time::timeout(Duration::from_secs(5), f.service.graceful_restart(1)),
        stop
    );
    assert!(
        matches!(result, Ok(Err(_))),
        "changed view was automatically restarted: {result:?}"
    );
    assert!(!f.clients[0].running.load(Ordering::SeqCst));
    assert!(f.service.client_states().read().await[0].manually_stopped);
    assert!(
        f.publication._docker.received_requests().await.unwrap()[offset..]
            .iter()
            .all(|r| !r.url.path().ends_with("/start"))
    );
}

#[tokio::test]
async fn b1_review_graceful_shutdown_observes_exited_sealed_id_when_name_is_replaced() {
    exercise_graceful_name_replacement(false, true, false, false).await;
}

#[tokio::test]
async fn b1_review_graceful_shutdown_does_not_report_replacement_exit_as_bound_exit() {
    exercise_graceful_name_replacement(true, false, false, false).await;
}

#[tokio::test]
async fn b1_review_graceful_auto_restart_restarts_only_exited_sealed_id_despite_replacement() {
    exercise_graceful_name_replacement(false, true, true, false).await;
}

#[tokio::test]
async fn b1_review_graceful_auto_restart_refuses_changed_configured_profile() {
    exercise_graceful_name_replacement(false, true, true, true).await;
}

async fn exercise_graceful_name_replacement(
    sealed_stays_running: bool,
    replacement_running: bool,
    auto: bool,
    change_assignment: bool,
) {
    let mut f = Fleet::new(1).await;
    f.service
        .client_lifecycle(1, LifecycleAction::Start)
        .await
        .unwrap();
    if auto {
        f.service
            .config
            .write()
            .headless
            .as_mut()
            .unwrap()
            .restart_policy = RestartPolicy::Auto;
    }
    f.clients[0].renamed.store(true, Ordering::SeqCst);
    let fika = wiremock::MockServer::start().await;
    let running = f.clients[0].running.clone();
    let config_handle = f.service.config.clone();
    if change_assignment {
        fs::write(
            f.publication
                .dirs
                .spt_server
                .join("SPT_Runtime/user/profiles/changed-profile.json"),
            br#"{"info":{"id":"changed-profile","username":"headless_extra"}}"#,
        )
        .unwrap();
    }
    Mock::given(method("POST"))
        .and(path_regex(r"/fika/api/restartheadless$"))
        .respond_with(move |request: &Request| {
            assert_eq!(
                serde_json::from_slice::<serde_json::Value>(&request.body).unwrap(),
                serde_json::json!({"profileId":"profile-3"})
            );
            running.store(sealed_stays_running, Ordering::SeqCst);
            if change_assignment {
                config_handle.write().headless.as_mut().unwrap().clients[0].profile_id =
                    Some("changed-profile".into());
            }
            ResponseTemplate::new(200)
        })
        .expect(1)
        .mount(&fika)
        .await;
    f.service.fika_client = Some(Arc::new(
        crate::fika::client::FikaClient::new(&fika.uri(), "fixture".into()).unwrap(),
    ));
    // The original exact ID still resolves, but its former human name now
    // resolves to an unrelated container with the opposite liveness.
    Mock::given(method("GET")).and(path_regex(r"/containers/fika-headless-1/json$"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "Id":"f".repeat(64), "Name":"/fika-headless-1",
            "State":{"Status":if replacement_running {"running"} else {"exited"},"Running":replacement_running}
        }))).mount(&f.publication._docker).await;
    let before = b1::read_view(&f.publication.dirs, 1).unwrap().unwrap();
    let request_offset = f
        .publication
        ._docker
        .received_requests()
        .await
        .unwrap()
        .len();
    let result = tokio::time::timeout(Duration::from_secs(5), f.service.graceful_restart(1)).await;
    if change_assignment {
        assert!(
            matches!(result, Ok(Err(_))),
            "a changed profile assignment was automatically restarted: {result:?}"
        );
    } else if sealed_stays_running {
        assert!(result.is_err(), "graceful shutdown declared the bound process exited just because the replacement exited: {result:?}");
    } else {
        assert!(
            matches!(result, Ok(Ok(GracefulResult::Exited))),
            "sealed process exited, but its running name replacement masked shutdown: {result:?}"
        );
    }
    let after = b1::read_view(&f.publication.dirs, 1).unwrap().unwrap();
    assert_eq!(after.binding, before.binding);
    assert_eq!(after.instance, before.instance);
    assert_eq!(after.roots["profile_id"], before.roots["profile_id"]);
    if auto && !change_assignment {
        assert!(
            f.clients[0].running.load(Ordering::SeqCst),
            "Auto policy did not restart the exited bound process"
        );
    } else {
        assert_eq!(
            after, before,
            "Manual shutdown observation changed durable ownership"
        );
    }
    let requests = f.publication._docker.received_requests().await.unwrap();
    let observations = &requests[request_offset..];
    let exact = format!("/containers/{}/json", f.clients[0].id);
    assert!(
        observations
            .iter()
            .any(|request| request.url.path().ends_with(exact.as_str())),
        "graceful shutdown never observed the sealed identity"
    );
    let start = format!("/containers/{}/start", f.clients[0].id);
    let starts = observations
        .iter()
        .filter(|request| {
            request.method.as_str() == "POST" && request.url.path().ends_with(start.as_str())
        })
        .count();
    assert_eq!(
        starts,
        usize::from(auto && !change_assignment),
        "Only an unchanged Auto assignment may issue one exact-ID Start"
    );
    assert!(observations.iter().all(|request| {
        !request.url.path().ends_with("/containers/fika-headless-1/json")
            && (request.method.as_str() == "GET"
                || (auto && !change_assignment && request.method.as_str() == "POST" && request.url.path().ends_with(start.as_str())))
    }), "graceful shutdown resolved a mutable name or dispatched an unauthorized lifecycle mutation");
}
