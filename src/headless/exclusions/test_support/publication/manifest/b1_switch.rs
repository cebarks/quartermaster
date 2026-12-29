use super::certification_fixture;
use crate::{
    config::{Config, HeadlessConfig},
    container::{CreateContainerOpts, OverlayMount, VolumeMount},
    headless::b1::{self, binding, mount, switch},
};
use std::{
    collections::HashMap,
    fs,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
};
use wiremock::{
    matchers::{method, path_regex},
    Mock, Request, ResponseTemplate,
};

#[tokio::test]
async fn b1_switch_waits_for_stop_then_starts_only_the_sealed_id() {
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
        headless: Some(HeadlessConfig {
            immutable_generations: true,
            restart_policy: crate::config::RestartPolicy::Manual,
            clients: vec![Default::default()],
            ..Default::default()
        }),
        ..Default::default()
    };
    let ctx = b1::Context {
        dirs: d,
        manager: &f.manager,
        db: &f.db,
        spt: &f.spt,
        config: &config,
    };
    let mut view = b1::View::new(1);
    let mut opts = CreateContainerOpts {
        name: "headless-1".into(),
        image: "local:test".into(),
        env: vec![],
        volumes: vec![],
        overlay_mounts: vec![OverlayMount {
            lower_dir: d.headless_base.clone(),
            upper_dir: d.headless_upper(1),
            work_dir: d.headless_work(1),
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
    assert!(opts.overlay_mounts.is_empty());
    let binds = opts
        .volumes
        .iter()
        .map(VolumeMount::to_bind_string)
        .collect::<Vec<_>>();
    let labels = opts.all_labels().into_iter().collect::<HashMap<_, _>>();
    let id = "b".repeat(64);
    let running = Arc::new(AtomicBool::new(false));
    let observed = running.clone();
    let started = AtomicBool::new(false);
    let sealed = id.clone();
    Mock::given(method("GET")).and(path_regex(format!("/containers/{id}/json$")))
        .respond_with(move |_:&Request| {
            let live=observed.load(Ordering::SeqCst);
            let has_started=started.fetch_or(live, Ordering::SeqCst) || live;
            let status=if live {"running"} else if has_started {"exited"} else {"created"};
            let started_at=if has_started {"2026-12-13T10:00:00Z"} else {"0001-01-01T00:00:00Z"};
            ResponseTemplate::new(200).set_body_json(serde_json::json!({"Id":sealed,"Name":"/headless-1","Config":{"Image":"local:test","Labels":labels},"HostConfig":{"Binds":binds},"State":{"Status":status,"Running":live,"StartedAt":started_at}}))
        }).mount(&f._docker).await;
    let start = running.clone();
    Mock::given(method("POST"))
        .and(path_regex(format!("/containers/{id}/start$")))
        .respond_with(move |_: &Request| {
            start.store(true, Ordering::SeqCst);
            ResponseTemplate::new(204)
        })
        .expect(2)
        .mount(&f._docker)
        .await;
    binding::seal(ctx, &mut view, &id).await.unwrap();
    let old = switch::prepare(ctx, 1).await.unwrap();
    {
        let t = crate::server_transition::acquire(d).await.unwrap();
        let p = crate::headless::exclusions::lifecycle::acquire(d, 1).unwrap();
        let g = b1::generation::desired(d).unwrap().unwrap();
        let mut selected = b1::read_view(d, 1).unwrap().unwrap();
        switch::mount_target(ctx, &t, &p, &mut selected, &g)
            .await
            .unwrap();
    }
    running.store(true, Ordering::SeqCst);
    f.write("BepInEx/plugins/Added.dll", b"new");
    assert!(switch::prepare(ctx, 1)
        .await
        .unwrap_err()
        .to_string()
        .contains("waiting_for_stop"));
    assert_eq!(
        b1::read_view(d, 1).unwrap().unwrap().selected.as_ref(),
        Some(&old)
    );
    use crate::client::{ClientHealth, ClientState, ContainerStatus};
    let mut client = ClientState {
        index: 1,
        container_name: "headless-1".into(),
        container_status: ContainerStatus::Running,
        fika_status: None,
        players: vec![],
        cpu_percent: None,
        memory_mb: None,
        restart_count: 0,
        last_restart: None,
        health: ClientHealth::Healthy,
        restarting: false,
        consecutive_failures: 0,
        first_seen: chrono::Utc::now(),
        manually_stopped: false,
        profile_id: Some("profile-1".into()),
        prev_fika_status: None,
    };
    Mock::given(method("GET"))
        .and(path_regex(r"/containers/json$"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([{"Id":id}])))
        .mount(&f._docker)
        .await;
    let worker = b1::worker::Worker::default();
    worker.tick(ctx, std::slice::from_ref(&client)).await;
    assert_eq!(
        b1::read_view(d, 1).unwrap().unwrap().selected.as_ref(),
        Some(&old)
    );
    assert_eq!(b1::status::SyncStatus::read(d, 1).state, "waiting_for_stop");
    let report = switch::diagnose(ctx, 1).await.unwrap();
    assert_eq!(report["ready"], false);
    assert_eq!(report["action"], "waiting_for_stop");
    assert!(report["payload_bytes"].as_u64().unwrap() >= 3);
    assert!(report["payload_paths"]
        .as_array()
        .unwrap()
        .iter()
        .any(|path| path == "BepInEx/plugins/Added.dll"));
    assert_eq!(
        b1::read_view(d, 1).unwrap().unwrap().selected.as_ref(),
        Some(&old)
    );
    assert!(
        b1::tree(d, &old.id).is_dir(),
        "running client must pin the old tree"
    );
    running.store(false, Ordering::SeqCst);
    client.container_status = ContainerStatus::Stopped;
    client.manually_stopped = true;
    worker.tick(ctx, std::slice::from_ref(&client)).await;
    let next = b1::read_view(d, 1).unwrap().unwrap().selected.unwrap();
    assert_eq!(b1::status::SyncStatus::read(d, 1).state, "current");
    assert_ne!(next.id, old.id);
    assert!(
        !b1::tree(d, &old.id).exists(),
        "the stopped switch should release the final reference"
    );
    assert!(b1::tree(d, &next.id).is_dir());
    let mut interrupted = b1::read_view(d, 1).unwrap().unwrap();
    interrupted.pending = Some(next.clone());
    b1::write_json(&b1::client_dir(d, 1).join("view.json"), &interrupted).unwrap();
    assert_eq!(b1::status::SyncStatus::read(d, 1).state, "pending");
    interrupted.pending = None;
    b1::write_json(&b1::client_dir(d, 1).join("view.json"), &interrupted).unwrap();
    assert!(!b1::upper(d, 1).join("BepInEx/plugins").exists());
    assert!(f
        ._docker
        .received_requests()
        .await
        .unwrap()
        .iter()
        .all(|r| r.method.as_str() == "GET"));
    let reads = f.https.request_count();
    client.container_status = ContainerStatus::Running;
    worker.tick(ctx, std::slice::from_ref(&client)).await;
    client.container_status = ContainerStatus::Stopped;
    // Hiding a sealed member is test-only evidence that an unchanged passive
    // transition does not reopen/hash payloads. Explicit launch still verifies.
    let member = b1::tree(d, &next.id).join("BepInEx/plugins/Added.dll");
    let hidden = d.root.join("held-payload");
    let parent = member.parent().unwrap();
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(parent, fs::Permissions::from_mode(0o755)).unwrap();
    fs::rename(&member, &hidden).unwrap();
    worker.tick(ctx, std::slice::from_ref(&client)).await;
    let unchanged_status = b1::status::SyncStatus::read(d, 1).state;
    fs::rename(&hidden, &member).unwrap();
    fs::set_permissions(parent, fs::Permissions::from_mode(0o555)).unwrap();
    assert_eq!(
        unchanged_status, "current",
        "unchanged transition read payload bytes"
    );
    assert_eq!(
        f.https.request_count(),
        reads,
        "stopped-current transition should not read publication payloads"
    );
    worker.expire_metadata();
    worker.tick(ctx, std::slice::from_ref(&client)).await;
    assert_eq!(
        f.https.request_count(),
        reads,
        "unchanged metadata refresh fetched full manifests"
    );
    // Another CLI can advance the selector while this Manual client stays stopped.
    f.write("BepInEx/plugins/AddedByCli.dll", b"from another publisher");
    let published = {
        let t = crate::server_transition::acquire(d).await.unwrap();
        b1::generation::publish(ctx, &t).await.unwrap().selection()
    };
    assert_ne!(published.id, next.id);
    worker.tick(ctx, std::slice::from_ref(&client)).await;
    let next = b1::read_view(d, 1).unwrap().unwrap().selected.unwrap();
    assert_eq!(
        next, published,
        "stopped worker missed another publisher's generation"
    );
    assert!(!switch::start_if(ctx, 1, async { false }).await.unwrap());
    assert!(!running.load(Ordering::SeqCst));
    assert!(b1::read_view(d, 1).unwrap().unwrap().start_id.is_none());
    switch::start(ctx, 1).await.unwrap();
    let active = b1::read_view(d, 1).unwrap().unwrap();
    assert_eq!(active.selected, Some(next.clone()));
    assert!(active.start_id.is_none());
    assert_eq!(active.binding.unwrap().id, id);
    assert_eq!(
        fs::read(d.headless_runtime(1).join("BepInEx/plugins/Added.dll")).unwrap(),
        b"new"
    );
    // A queued Ready restart must not undo a Stop that won its guards.
    running.store(false, Ordering::SeqCst);
    switch::restart_if(ctx, 1, id.clone(), || async { true })
        .await
        .unwrap();
    assert!(!running.load(Ordering::SeqCst));
    running.store(true, Ordering::SeqCst);
    f.write("BepInEx/plugins/AfterRestart.dll", b"latest");
    {
        let t = crate::server_transition::acquire(d).await.unwrap();
        b1::generation::publish(ctx, &t).await.unwrap();
    }
    client.container_status = ContainerStatus::Running;
    worker.tick(ctx, std::slice::from_ref(&client)).await;
    assert_eq!(b1::status::SyncStatus::read(d, 1).state, "waiting_for_stop");
    let stop = running.clone();
    Mock::given(method("POST"))
        .and(path_regex(format!("/containers/{id}/stop$")))
        .respond_with(move |_: &Request| {
            stop.store(false, Ordering::SeqCst);
            ResponseTemplate::new(204)
        })
        .mount(&f._docker)
        .await;
    switch::restart(ctx, 1, 10).await.unwrap();
    assert_eq!(b1::status::SyncStatus::read(d, 1).state, "current");
    assert!(b1::tree(d, &next.id).is_dir(), "old tree awaits collection");
    // Desired was already observed before explicit restart, so this exercises
    // collection after a lifecycle reference release, not new publication.
    worker.tick(ctx, std::slice::from_ref(&client)).await;
    assert!(
        !b1::tree(d, &next.id).exists(),
        "last released tree was not collected"
    );
    assert!(running.load(Ordering::SeqCst));
    mount::disable_synthetic(d);
}

mod review {
    use super::super::B1Publication;
    use super::*;
    use std::sync::Mutex;

    struct ReviewClient {
        f: B1Publication,
        config: Config,
        id: String,
        inspect: Arc<Mutex<serde_json::Value>>,
        start_runs: Arc<AtomicBool>,
        stop_confirms: Arc<AtomicBool>,
    }

    impl ReviewClient {
        async fn mounted() -> Self {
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
                headless: Some(HeadlessConfig {
                    immutable_generations: true,
                    restart_policy: crate::config::RestartPolicy::Manual,
                    clients: vec![Default::default()],
                    ..Default::default()
                }),
                ..Default::default()
            };
            let mut view = b1::View::new(1);
            let mut opts = CreateContainerOpts {
                name: "headless-1".into(),
                image: "local:test".into(),
                env: vec![],
                volumes: vec![],
                overlay_mounts: vec![OverlayMount {
                    lower_dir: d.headless_base.clone(),
                    upper_dir: d.headless_upper(1),
                    work_dir: d.headless_work(1),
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
            fs::create_dir_all(b1::upper(d, 1).join("BepInEx/config")).unwrap();
            fs::write(
                b1::upper(d, 1).join("BepInEx/config/operator.cfg"),
                b"preserve private configuration",
            )
            .unwrap();
            let binds = opts
                .volumes
                .iter()
                .map(VolumeMount::to_bind_string)
                .collect::<Vec<_>>();
            let labels = opts.all_labels().into_iter().collect::<HashMap<_, _>>();
            let id = "b".repeat(64);
            let inspect = Arc::new(Mutex::new(serde_json::json!({
                "Id": id,
                "Name": "/headless-1",
                "Config": {"Image": "local:test", "Labels": labels},
                "HostConfig": {"Binds": binds},
                "State": {
                    "Status": "created", "Running": false, "Pid": 0,
                    "StartedAt": "0001-01-01T00:00:00Z"
                }
            })));
            let observed = inspect.clone();
            Mock::given(method("GET"))
                .and(path_regex(format!("/containers/{id}/json$")))
                .respond_with(move |_: &Request| {
                    let info = observed.lock().unwrap();
                    if info.is_null() {
                        ResponseTemplate::new(500).set_body_json(
                            serde_json::json!({"message": "synthetic inspect unavailable"}),
                        )
                    } else {
                        ResponseTemplate::new(200).set_body_json(info.clone())
                    }
                })
                .mount(&f._docker)
                .await;
            let start_runs = Arc::new(AtomicBool::new(false));
            let accepted = start_runs.clone();
            let started = inspect.clone();
            Mock::given(method("POST"))
                .and(path_regex(format!("/containers/{id}/start$")))
                .respond_with(move |_: &Request| {
                    if accepted.load(Ordering::SeqCst) {
                        started.lock().unwrap()["State"] = serde_json::json!({
                            "Status": "running", "Running": true, "Pid": 42,
                            "StartedAt": "2026-12-17T12:00:00Z"
                        });
                    }
                    // Model a lost RPC outcome after either dispatch outcome,
                    // leaving the real launch path to persist its Start pin.
                    ResponseTemplate::new(500).set_body_json(
                        serde_json::json!({"message": "synthetic lost Start response"}),
                    )
                })
                .mount(&f._docker)
                .await;
            let stopped = inspect.clone();
            let stop_confirms = Arc::new(AtomicBool::new(true));
            let confirms = stop_confirms.clone();
            Mock::given(method("POST"))
                .and(path_regex(format!("/containers/{id}/stop$")))
                .respond_with(move |_: &Request| {
                    if confirms.load(Ordering::SeqCst) {
                        stopped.lock().unwrap()["State"] = serde_json::json!({
                            "Status": "exited", "Running": false, "Pid": 0,
                            "StartedAt": "2026-12-17T12:00:00Z"
                        });
                    }
                    ResponseTemplate::new(204)
                })
                .mount(&f._docker)
                .await;
            let client = Self {
                f,
                config,
                id,
                inspect,
                start_runs,
                stop_confirms,
            };
            binding::seal(client.ctx(), &mut view, &client.id)
                .await
                .unwrap();
            {
                let t = crate::server_transition::acquire(&client.f.dirs)
                    .await
                    .unwrap();
                let p = crate::headless::exclusions::lifecycle::acquire(&client.f.dirs, 1).unwrap();
                let g = b1::generation::publish(client.ctx(), &t).await.unwrap();
                switch::mount_target(client.ctx(), &t, &p, &mut view, &g)
                    .await
                    .unwrap();
            }
            assert!(client.view().bootstrap.is_none());
            client
        }

        fn ctx(&self) -> b1::Context<'_> {
            b1::Context {
                dirs: &self.f.dirs,
                manager: &self.f.manager,
                db: &self.f.db,
                spt: &self.f.spt,
                config: &self.config,
            }
        }

        fn view(&self) -> b1::View {
            b1::read_view(&self.f.dirs, 1).unwrap().unwrap()
        }

        fn receipt(&self) -> Vec<u8> {
            fs::read(b1::client_dir(&self.f.dirs, 1).join("view.json")).unwrap()
        }

        async fn interrupt_start(&self, running: bool) -> b1::View {
            self.start_runs.store(running, Ordering::SeqCst);
            let error = switch::start(self.ctx(), 1).await.unwrap_err();
            assert!(error.to_string().contains("failed to start container"));
            let pinned = self.view();
            assert!(pinned.start_id.is_some());
            assert!(pinned.mount.is_some());
            assert!(pinned.bootstrap.is_none());
            pinned
        }

        fn detach_without_updating_receipt(&self, view: &b1::View) {
            let d = &self.f.dirs;
            let m = view.mount.as_ref().unwrap();
            mount::detach(d, &d.headless_base, view, m).unwrap();
            assert!(mount::verify(d, &d.headless_base, view, m).is_err());
            mount::unmounted(d, 1).unwrap();
            assert_eq!(self.view(), *view);
        }

        async fn assert_requests(&self, starts: usize, stops: usize) {
            let requests = self.f._docker.received_requests().await.unwrap();
            let start = format!("/containers/{}/start", self.id);
            let stop = format!("/containers/{}/stop", self.id);
            assert_eq!(
                requests
                    .iter()
                    .filter(|r| r.url.path().ends_with(&start))
                    .count(),
                starts,
                "reconciliation must not dispatch duplicate Start"
            );
            assert_eq!(
                requests
                    .iter()
                    .filter(|r| r.url.path().ends_with(&stop))
                    .count(),
                stops
            );
            assert!(
                requests.iter().all(|r| {
                    !r.url.path().contains("/containers/headless-1/")
                        && (r.method.as_str() != "POST"
                            || r.url.path().ends_with(&start)
                            || r.url.path().ends_with(&stop))
                }),
                "lifecycle RPCs must use only the sealed ID, not a name or replacement"
            );
        }

        async fn assert_reconciled(&self, before: &b1::View, starts: usize, stops: usize) {
            let d = &self.f.dirs;
            let after = self.view();
            assert!(after.start_id.is_none());
            assert!(after.mount.is_none());
            assert_eq!(after.instance, before.instance);
            assert_eq!(after.binding, before.binding);
            assert_eq!(after.roots, before.roots);
            assert_eq!(after.selected, before.selected);
            assert_eq!(after.pending, before.pending);
            assert_eq!(after.bootstrap, before.bootstrap);
            assert_eq!(after.baseline, before.baseline);
            assert_eq!(after.private, before.private);
            binding::verify_unmounted_roots(&after).unwrap();
            mount::unmounted(d, 1).unwrap();
            assert!(b1::tree(d, &after.selected.as_ref().unwrap().id).is_dir());
            assert_eq!(
                fs::read(b1::upper(d, 1).join("BepInEx/config/operator.cfg")).unwrap(),
                b"preserve private configuration"
            );
            self.assert_requests(starts, stops).await;
        }
    }

    impl Drop for ReviewClient {
        fn drop(&mut self) {
            mount::disable_synthetic(&self.f.dirs);
        }
    }

    #[tokio::test]
    async fn b1_review_stop_releases_dead_detached_helper_receipt() {
        let client = ReviewClient::mounted().await;
        let before = client.view();
        client.detach_without_updating_receipt(&before);

        switch::stop(client.ctx(), 1)
            .await
            .expect("exact stopped client with no helper or mount must release stale custody");

        client.assert_reconciled(&before, 0, 0).await;
    }

    #[tokio::test]
    async fn b1_review_stop_preserves_receipt_for_replaced_live_helper() {
        let client = ReviewClient::mounted().await;
        let before = client.receipt();
        mount::replace_synthetic_helper(&client.f.dirs, 1).unwrap();
        let view = client.view();
        assert!(mount::verify(
            &client.f.dirs,
            &client.f.dirs.headless_base,
            &view,
            view.mount.as_ref().unwrap(),
        )
        .is_err());
        assert!(mount::unmounted(&client.f.dirs, 1).is_err());

        assert!(switch::stop(client.ctx(), 1).await.is_err());

        assert_eq!(client.receipt(), before);
        client.assert_requests(0, 0).await;
    }

    #[tokio::test]
    async fn b1_review_detached_reconciliation_preserves_invalid_mount_receipt() {
        let client = ReviewClient::mounted().await;
        let original = client.view();
        client.detach_without_updating_receipt(&original);
        let corruptions: [(&str, fn(&mut mount::Mount)); 5] = [
            ("unit", |m| m.unit = "unrelated-helper.service".into()),
            ("argv", |m| m.argv.push("unexpected".into())),
            ("lower order", |m| m.lower.swap(0, 1)),
            ("mount identity", |m| {
                let mut value = serde_json::to_value(&*m).unwrap();
                value["mount_id"] = 0.into();
                *m = serde_json::from_value(value).unwrap();
            }),
            ("work", |m| m.work = m.upper.clone()),
        ];
        for (case, corrupt) in corruptions {
            let mut view = original.clone();
            corrupt(view.mount.as_mut().unwrap());
            b1::save_view(&client.f.dirs, &view).unwrap();
            let before = client.receipt();

            assert!(switch::stop(client.ctx(), 1).await.is_err(), "{case}");

            assert_eq!(client.receipt(), before, "lost receipt for {case}");
            client.assert_requests(0, 0).await;
        }
    }

    #[tokio::test]
    async fn b1_review_detached_reconciliation_preserves_replaced_runtime_root() {
        let client = ReviewClient::mounted().await;
        let view = client.view();
        client.detach_without_updating_receipt(&view);
        let runtime = client.f.dirs.headless_runtime(1);
        fs::rename(
            &runtime,
            client.f.dirs.root.join("retained-original-runtime"),
        )
        .unwrap();
        fs::create_dir(&runtime).unwrap();
        let before = client.receipt();

        assert!(switch::stop(client.ctx(), 1).await.is_err());

        assert_eq!(client.receipt(), before);
        client.assert_requests(0, 0).await;
    }

    #[tokio::test]
    async fn b1_review_stop_reconciles_ordinary_start_running_without_duplicate_start() {
        let client = ReviewClient::mounted().await;
        let before = client.interrupt_start(true).await;
        assert!(switch::start(client.ctx(), 1).await.is_err());
        assert_eq!(client.view(), before);

        switch::stop(client.ctx(), 1)
            .await
            .expect("explicit Stop must reconcile an exact running ordinary Start outcome");

        assert_eq!(client.inspect.lock().unwrap()["State"]["Running"], false);
        client.assert_reconciled(&before, 1, 1).await;
    }

    #[tokio::test]
    async fn b1_review_stop_reconciles_ordinary_start_stopped_without_duplicate_start() {
        let client = ReviewClient::mounted().await;
        let before = client.interrupt_start(false).await;
        assert!(switch::start(client.ctx(), 1).await.is_err());
        assert_eq!(client.view(), before);
        // A prior Start error is a reason, not a contradictory liveness proof.
        client.inspect.lock().unwrap()["State"]["Error"] = "previous start failed".into();

        switch::stop(client.ctx(), 1)
            .await
            .expect("explicit Stop must reconcile an exact stopped ordinary Start outcome");

        client.assert_reconciled(&before, 1, 0).await;
    }

    #[tokio::test]
    async fn b1_review_stop_reconciles_stopped_start_after_helper_loss() {
        let client = ReviewClient::mounted().await;
        let before = client.interrupt_start(false).await;
        client.detach_without_updating_receipt(&before);

        switch::stop(client.ctx(), 1)
            .await
            .expect("exact stopped proof must reconcile Start and already-detached mount together");

        client.assert_reconciled(&before, 1, 0).await;
    }

    #[tokio::test]
    async fn b1_review_stop_retains_ordinary_start_pins_on_uncertain_or_wrong_identity() {
        let client = ReviewClient::mounted().await;
        client.interrupt_start(false).await;
        let before = client.receipt();
        let exact = client.inspect.lock().unwrap().clone();
        let mut missing_state = exact.clone();
        missing_state["State"]
            .as_object_mut()
            .unwrap()
            .remove("Running");
        let mut contradictory = exact.clone();
        contradictory["State"]["Status"] = "running".into();
        let mut replacement = exact.clone();
        replacement["Id"] = "c".repeat(64).into();
        let mut wrong_binds = exact.clone();
        wrong_binds["HostConfig"]["Binds"] = serde_json::json!([]);
        let mut live_pid = exact.clone();
        live_pid["State"]["Pid"] = 42.into();
        let mut paused = exact.clone();
        paused["State"]["Paused"] = true.into();
        let mut restarting = exact.clone();
        restarting["State"]["Restarting"] = true.into();
        let mut dead = exact.clone();
        dead["State"]["Dead"] = true.into();
        for (case, info) in [
            ("inspect unavailable", serde_json::Value::Null),
            ("missing running state", missing_state),
            ("contradictory state", contradictory),
            ("same name but replacement ID", replacement),
            ("changed binds", wrong_binds),
            ("stopped with live PID", live_pid),
            ("stopped but paused", paused),
            ("stopped but restarting", restarting),
            ("contradictory dead state", dead),
        ] {
            *client.inspect.lock().unwrap() = info;

            assert!(switch::stop(client.ctx(), 1).await.is_err(), "{case}");

            assert_eq!(client.receipt(), before, "lost evidence for {case}");
            client.assert_requests(1, 0).await;
        }
    }

    #[tokio::test]
    async fn b1_review_stop_retains_start_pin_when_engine_does_not_stop() {
        let client = ReviewClient::mounted().await;
        client.interrupt_start(true).await;
        client.stop_confirms.store(false, Ordering::SeqCst);
        let before = client.receipt();

        assert!(switch::stop(client.ctx(), 1).await.is_err());

        assert_eq!(
            client.receipt(),
            before,
            "Stop RPC alone must not release custody"
        );
        assert!(mount::unmounted(&client.f.dirs, 1).is_err());
        client.assert_requests(1, 1).await;
    }

    #[tokio::test]
    async fn b1_review_stop_retains_start_pin_when_mount_proof_is_ambiguous() {
        let client = ReviewClient::mounted().await;
        client.interrupt_start(false).await;
        mount::replace_synthetic_helper(&client.f.dirs, 1).unwrap();
        let before = client.receipt();

        assert!(switch::stop(client.ctx(), 1).await.is_err());

        assert_eq!(
            client.receipt(),
            before,
            "failed detach must not acknowledge Start"
        );
        assert!(mount::unmounted(&client.f.dirs, 1).is_err());
        client.assert_requests(1, 0).await;
    }

    #[tokio::test]
    async fn b1_review_ordinary_stop_does_not_acknowledge_bootstrap_start_pin() {
        let client = ReviewClient::mounted().await;
        let mut view = client.view();
        view.bootstrap = Some(b1::bootstrap::Attempt {
            id: b1::token(),
            phase: "config_start_intent".into(),
        });
        b1::save_view(&client.f.dirs, &view).unwrap();
        {
            let t = crate::server_transition::acquire(&client.f.dirs)
                .await
                .unwrap();
            let p = crate::headless::exclusions::lifecycle::acquire(&client.f.dirs, 1).unwrap();
            let g = b1::generation::desired(&client.f.dirs).unwrap().unwrap();
            let error = switch::launch(client.ctx(), &t, &p, &mut view, &g)
                .await
                .unwrap_err();
            assert!(error.to_string().contains("failed to start container"));
        }
        let before = client.receipt();
        assert!(client.view().start_id.is_some());

        assert!(switch::stop(client.ctx(), 1).await.is_err());

        assert_eq!(
            client.receipt(),
            before,
            "bootstrap resume owns this dispatch receipt"
        );
        client.assert_requests(1, 0).await;
    }
}
