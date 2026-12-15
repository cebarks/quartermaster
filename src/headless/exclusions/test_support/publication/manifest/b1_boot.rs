use super::certification_fixture;
use crate::{
    config::{Config, HeadlessConfig},
    container::{CreateContainerOpts, OverlayMount},
    headless::b1::{self, bootstrap, mount},
};
use std::{
    fs,
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc,
    },
};
use wiremock::{
    matchers::{method, path_regex},
    Mock, Request, ResponseTemplate,
};

#[tokio::test]
async fn b1_boot_create_then_explicit_resume_uses_new_generation_and_exact_id() {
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
    let id = "c".repeat(64);
    let running = Arc::new(AtomicBool::new(false));
    let starts = Arc::new(AtomicUsize::new(0));
    let opts = CreateContainerOpts {
        name: "headless-1".into(),
        image: "local:test".into(),
        env: vec![("PROFILE_ID".into(), "profile-1".into())],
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
    let bind_id = id.clone();
    Mock::given(method("POST"))
        .and(path_regex(r"/containers/create.*$"))
        .respond_with(move |_: &Request| {
            ResponseTemplate::new(201)
                .set_body_json(serde_json::json!({"Id":bind_id,"Warnings":[]}))
        })
        .mount(&f._docker)
        .await;
    let id_for_inspect = id.clone();
    let inspect_running = running.clone();
    let inspect_starts = starts.clone();
    let view_path = b1::client_dir(d, 1).join("view.json");
    Mock::given(method("GET")).and(path_regex(format!(r"/containers/{id}/json$")))
        .respond_with(move |_: &Request| {
            let live = inspect_running.load(Ordering::SeqCst);
            let status = if live { "running" } else if inspect_starts.load(Ordering::SeqCst) == 0 { "created" } else { "exited" };
            let view: serde_json::Value = serde_json::from_slice(&fs::read(&view_path).unwrap()).unwrap();
            let proof = &view["roots"]["b1_binding_request"];
            ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "Id": id_for_inspect, "Name":"/headless-1",
                "Config":{"Image":"local:test","Labels":proof["labels"]},
                "HostConfig":{"Binds":proof["requested_binds"]},
                "State":{"Status":status,"Running":live,"Paused":false,"Restarting":false,"StartedAt":if inspect_starts.load(Ordering::SeqCst) == 0 {""} else {"2026-12-13T10:00:00Z"}}
            }))
        }).mount(&f._docker).await;
    let first_running = running.clone();
    let first_starts = starts.clone();
    let runtime = d.headless_runtime(1);
    let backing = b1::upper(d, 1);
    Mock::given(method("POST"))
        .and(path_regex(format!(r"/containers/{id}/start$")))
        .respond_with(move |_: &Request| {
            let ordinal = first_starts.fetch_add(1, Ordering::SeqCst);
            if ordinal == 0 {
                let config_path = runtime.join("BepInEx/config/com.fika.core.cfg");
                fs::create_dir_all(config_path.parent().unwrap()).unwrap();
                // The test projection has no kernel copy-up. Model the game's
                // write in both the live view and its durable upper.
                let bytes = b"[Network]\nUDP Port = 9001\nOperator = retained\n";
                fs::write(config_path, bytes).unwrap();
                fs::write(backing.join("BepInEx/config/com.fika.core.cfg"), bytes).unwrap();
            }
            first_running.store(true, Ordering::SeqCst);
            ResponseTemplate::new(204)
        })
        .mount(&f._docker)
        .await;
    let stop_running = running.clone();
    Mock::given(method("POST"))
        .and(path_regex(format!(r"/containers/{id}/stop.*$")))
        .respond_with(move |_: &Request| {
            stop_running.store(false, Ordering::SeqCst);
            ResponseTemplate::new(204)
        })
        .expect(1)
        .mount(&f._docker)
        .await;

    let t = crate::server_transition::acquire(d).await.unwrap();
    let p = Arc::new(crate::headless::exclusions::PolicyOperationGuard::acquire(d, 1).unwrap());
    bootstrap::create_locked(ctx, 1, opts, "profile-1", &t, &p)
        .await
        .unwrap();
    let attempt = b1::read_view(d, 1).unwrap().unwrap().bootstrap.unwrap();
    assert_eq!(attempt.phase, "config_running");
    assert_eq!(starts.load(Ordering::SeqCst), 1);
    assert_eq!(
        fs::read(
            d.headless_runtime(1)
                .join("BepInEx/config/com.fika.core.cfg")
        )
        .unwrap(),
        b"[Network]\nUDP Port = 9001\nOperator = retained\n"
    );

    // The continuation must not monopolize source serialization while waiting for config boot.
    drop(p);
    drop(t);
    f.write("BepInEx/plugins/Updated.dll", b"new certified payload");
    let t = crate::server_transition::acquire(d).await.unwrap();
    let expected = crate::headless::b1::generation::publish(ctx, &t)
        .await
        .unwrap();
    drop(t);
    // Model a crash after the config process became live but before the
    // launcher's durable start-intent acknowledgement was saved.
    let mut interrupted = b1::read_view(d, 1).unwrap().unwrap();
    interrupted.start_id = Some("pending-dispatch".into());
    b1::save_view(d, &interrupted).unwrap();
    // Explicit resume proves the existing process and mount, acknowledges the
    // dispatch, then continues without duplicating the config Start.
    bootstrap::resume(ctx, 1, &attempt.id).await.unwrap();

    let view = b1::read_view(d, 1).unwrap().unwrap();
    assert!(view.bootstrap.is_none());
    assert_eq!(view.binding.as_ref().unwrap().id, id);
    assert_eq!(view.selected.as_ref().unwrap().id, expected.id);
    assert_eq!(starts.load(Ordering::SeqCst), 2);
    let patched = fs::read(b1::upper(d, 1).join("BepInEx/config/com.fika.core.cfg")).unwrap();
    assert!(
        String::from_utf8_lossy(&patched).contains("Operator = retained"),
        "operator setting was lost: {patched:?}"
    );
    assert!(String::from_utf8_lossy(&patched).contains("UDP Port = 25565"));
    assert_eq!(
        fs::read(d.headless_runtime(1).join("BepInEx/plugins/Updated.dll")).unwrap(),
        b"new certified payload"
    );
    let requests = f._docker.received_requests().await.unwrap();
    let stops = requests
        .iter()
        .filter(|r| r.method.as_str() == "POST" && r.url.path().contains("/stop"))
        .count();
    let lifecycle_ids = requests
        .iter()
        .filter(|r| {
            r.method.as_str() == "POST"
                && (r.url.path().ends_with("/start") || r.url.path().ends_with("/stop"))
        })
        .map(|r| r.url.path().to_owned())
        .collect::<Vec<_>>();
    assert_eq!(
        stops, 1,
        "only the authorized config boot may be stopped: {lifecycle_ids:?}"
    );
    assert!(lifecycle_ids.iter().all(|path| path.contains(&id)));
    mount::disable_synthetic(d);
}
