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
