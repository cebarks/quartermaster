use super::*;
use std::os::unix::fs::MetadataExt;

#[derive(Default)]
struct RebuiltClient {
    create: Option<serde_json::Value>,
    running: bool,
    starts: usize,
    stops: usize,
}

#[tokio::test]
async fn b1_review_retirement_middle_success_completes_suffix_bootstrap_without_touching_prefix() {
    let f = Fleet::new(3).await;
    let d = &f.publication.dirs;
    for index in 1..=3 {
        f.service
            .client_lifecycle(index, LifecycleAction::Start)
            .await
            .unwrap();
    }
    let prefix = b1::read_view(d, 1).unwrap().unwrap();
    let prefix_upper = fs::metadata(b1::upper(d, 1)).unwrap();
    let prefix_wine = fs::metadata(d.headless_wine_prefix(1)).unwrap();
    let private = fs::read(b1::upper(d, 1).join("BepInEx/config/operator.cfg")).unwrap();
    let registry = fs::read(d.headless_wine_prefix(1).join("operator.reg")).unwrap();
    let retired = (2..=3)
        .map(|index| b1::read_view(d, index).unwrap().unwrap())
        .collect::<Vec<_>>();

    // Discovery is optional when GitHub has no ZIP asset; only its transport is
    // replaced. Real source certification, bindings and mount proofs still run.
    b1::write_json(
        &b1::policy(d).join("test-release-discovery.json"),
        &serde_json::json!({
            "tag_name": "v0.0.0-fixture", "assets": []
        }),
    )
    .unwrap();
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
    let prefix_inspect = f
        .publication
        .manager
        .inspect(&f.clients[0].id)
        .await
        .unwrap();
    Mock::given(method("GET"))
        .and(path_regex(r"/containers/fika-headless-1/json$"))
        .respond_with(ResponseTemplate::new(200).set_body_json(prefix_inspect))
        .mount(&f.publication._docker)
        .await;

    let id = "c".repeat(64);
    let rebuilt = Arc::new(parking_lot::Mutex::new(RebuiltClient::default()));
    let listed = rebuilt.clone();
    let listed_id = id.clone();
    let originals = f
        .clients
        .iter()
        .enumerate()
        .map(|(offset, client)| {
            (
                offset + 1,
                client.id.clone(),
                client.removed.clone(),
                client.running.clone(),
            )
        })
        .collect::<Vec<_>>();
    Mock::given(method("GET"))
        .and(path_regex(r"/containers/json$"))
        .respond_with(move |_: &Request| {
            let mut clients = originals
                .iter()
                .filter(|(_, _, removed, _)| !removed.load(Ordering::SeqCst))
                .map(|(index, id, _, running)| {
                    serde_json::json!({
                        "Id": id, "Names": [format!("/fika-headless-{index}")],
                        "State": if running.load(Ordering::SeqCst) {"running"} else {"exited"}
                    })
                })
                .collect::<Vec<_>>();
            let current = listed.lock();
            if current.create.is_some() {
                clients.push(serde_json::json!({
                    "Id": listed_id, "Names": ["/fika-headless-2"],
                    "State": if current.running {"running"} else {"exited"}
                }));
            }
            ResponseTemplate::new(200).set_body_json(clients)
        })
        .mount(&f.publication._docker)
        .await;

    let created = rebuilt.clone();
    let created_id = id.clone();
    Mock::given(method("POST"))
        .and(path_regex(r"/containers/create$"))
        .respond_with(move |request: &Request| {
            assert!(request
                .url
                .query_pairs()
                .any(|(key, value)| key == "name" && value == "fika-headless-2"));
            let body: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
            assert_eq!(body["Image"], "local:client-3");
            assert!(body["Env"]
                .as_array()
                .unwrap()
                .iter()
                .any(|env| env == "PROFILE_ID=profile-1"));
            let mut current = created.lock();
            assert!(
                current.create.is_none(),
                "duplicate Create for the surviving suffix"
            );
            current.create = Some(body);
            ResponseTemplate::new(201)
                .set_body_json(serde_json::json!({"Id":created_id,"Warnings":[]}))
        })
        .expect(1)
        .mount(&f.publication._docker)
        .await;
    let inspected = rebuilt.clone();
    let inspected_id = id.clone();
    Mock::given(method("GET")).and(path_regex(format!(r"/containers/({id}|fika-headless-2)/json$")))
        .respond_with(move |_: &Request| {
            let current = inspected.lock();
            let Some(body) = &current.create else {
                return ResponseTemplate::new(404).set_body_json(serde_json::json!({"message":"No such container"}));
            };
            // Echo what the engine actually received, not the desired durable
            // receipt: a wrong Create binding cannot certify itself.
            ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "Id": inspected_id, "Name": "/fika-headless-2",
                "Config": {"Image": body["Image"], "Labels": body["Labels"], "Env": body["Env"]},
                "HostConfig": body["HostConfig"],
                "State": {"Status": if current.running {"running"} else if current.starts == 0 {"created"} else {"exited"},
                    "Running": current.running, "Paused": false, "Restarting": false,
                    "StartedAt": if current.starts == 0 {"0001-01-01T00:00:00Z"} else {"2026-12-17T11:00:00Z"}}
            }))
        }).mount(&f.publication._docker).await;
    let started = rebuilt.clone();
    let runtime_config = d
        .headless_runtime(2)
        .join("BepInEx/config/com.fika.core.cfg");
    let upper_config = b1::upper(d, 2).join("BepInEx/config/com.fika.core.cfg");
    Mock::given(method("POST")).and(path_regex(format!(r"/containers/{id}/start$")))
        .respond_with(move |_: &Request| {
            let mut current = started.lock();
            assert!(current.create.is_some() && !current.running);
            if current.starts == 0 {
                let generated = b"[Network]\nUDP Port = 9001\nUse UPnP = true\nForce IP = \nOperator = suffix-generated\n[Hidden]\nLast Version = old\n";
                fs::create_dir_all(runtime_config.parent().unwrap()).unwrap();
                // Synthetic mounts have no kernel copy-up; model the game's
                // write in both the live view and its private durable backing.
                fs::write(&runtime_config, generated).unwrap();
                fs::write(&upper_config, generated).unwrap();
            } else {
                assert_eq!(current.starts, 1, "unexpected extra playable Start");
                let patched = fs::read_to_string(&runtime_config).unwrap();
                assert!(patched.contains("UDP Port = 25566\n"));
                assert!(patched.contains("Use UPnP = false\n"));
                assert!(patched.contains("Operator = suffix-generated\n"));
                assert_eq!(fs::read(&runtime_config).unwrap(), fs::read(&upper_config).unwrap());
            }
            current.starts += 1;
            current.running = true;
            ResponseTemplate::new(204)
        }).expect(2).mount(&f.publication._docker).await;
    let stopped = rebuilt.clone();
    Mock::given(method("POST"))
        .and(path_regex(format!(r"/containers/{id}/stop$")))
        .respond_with(move |_: &Request| {
            let mut current = stopped.lock();
            assert!(
                current.running && current.starts == 1,
                "only config boot may be stopped"
            );
            current.running = false;
            current.stops += 1;
            ResponseTemplate::new(204)
        })
        .expect(1)
        .mount(&f.publication._docker)
        .await;

    let offset = f
        .publication
        ._docker
        .received_requests()
        .await
        .unwrap()
        .len();
    let op = f.service.delete(2, false).await.unwrap();
    let status = retirement_operation_status(&f.service, op).await;
    assert!(
        matches!(status, OperationStatus::Completed),
        "middle deletion did not complete suffix bootstrap: {status:?}"
    );
    assert!(!f.service.converging.load(Ordering::Acquire));
    assert!(!crate::headless::service::b1_retirement_pending(d).unwrap());
    assert!(!b1::policy(d).join("retirement-operation.json").exists());
    let saved = Config::load(&d.config_path()).unwrap();
    let headless = saved.headless.as_ref().unwrap();
    assert_eq!(
        headless
            .clients
            .iter()
            .map(|client| client.profile_id.as_deref())
            .collect::<Vec<_>>(),
        vec![Some("profile-3"), Some("profile-1")]
    );
    assert_eq!(headless.clients[0].image.as_deref(), Some("local:client-1"));
    assert_eq!(headless.clients[1].image.as_deref(), Some("local:client-3"));
    assert_eq!(f.service.config.read().headless.as_ref(), Some(headless));

    assert_eq!(
        b1::read_view(d, 1).unwrap().as_ref(),
        Some(&prefix),
        "prefix ID/profile/generation/mount changed"
    );
    assert_eq!(prefix.binding.as_ref().unwrap().id, f.clients[0].id);
    assert_eq!(prefix.roots["profile_id"], "profile-3");
    assert!(f.clients[0].running.load(Ordering::SeqCst));
    assert!(!f.clients[0].removed.load(Ordering::SeqCst));
    let after_upper = fs::metadata(b1::upper(d, 1)).unwrap();
    let after_wine = fs::metadata(d.headless_wine_prefix(1)).unwrap();
    assert_eq!(
        (after_upper.dev(), after_upper.ino()),
        (prefix_upper.dev(), prefix_upper.ino())
    );
    assert_eq!(
        (after_wine.dev(), after_wine.ino()),
        (prefix_wine.dev(), prefix_wine.ino())
    );
    assert_eq!(
        fs::read(b1::upper(d, 1).join("BepInEx/config/operator.cfg")).unwrap(),
        private
    );
    assert_eq!(
        fs::read(d.headless_wine_prefix(1).join("operator.reg")).unwrap(),
        registry
    );
    mount::verify(d, &d.headless_base, &prefix, prefix.mount.as_ref().unwrap()).unwrap();

    for old in &retired {
        assert!(f.clients[(old.index - 1) as usize]
            .removed
            .load(Ordering::SeqCst));
        assert!(!f.clients[(old.index - 1) as usize]
            .running
            .load(Ordering::SeqCst));
        let archived = b1::read_json::<b1::View>(
            &b1::policy(d)
                .join("retired")
                .join(&old.instance)
                .join("client/view.json"),
        )
        .unwrap()
        .unwrap();
        let mut unmounted = old.clone();
        unmounted.mount = None;
        assert_eq!(archived, unmounted);
    }
    assert!(b1::read_view(d, 3).unwrap().is_none());
    let suffix = b1::read_view(d, 2).unwrap().unwrap();
    assert!(retired.iter().all(|old| old.instance != suffix.instance));
    assert_eq!(suffix.binding.as_ref().unwrap().id, id);
    assert_eq!(suffix.roots["profile_id"], "profile-1");
    assert!(
        suffix.bootstrap.is_none() && suffix.pending.is_none() && suffix.start_id.is_none(),
        "completed suffix retained a bootstrap/switch/Start operation: {suffix:?}"
    );
    assert!(suffix
        .private
        .get("patch_intent")
        .is_none_or(serde_json::Value::is_null));
    let mounted = suffix.mount.as_ref().unwrap();
    assert_eq!(mounted.generation, suffix.selected.as_ref().unwrap().id);
    mount::verify(d, &d.headless_base, &suffix, mounted).unwrap();
    assert!(binding::inspect(
        b1::Context {
            dirs: d,
            manager: &f.publication.manager,
            db: &f.publication.db,
            spt: &f.publication.spt,
            config: &saved,
        },
        &suffix
    )
    .await
    .unwrap());
    {
        let current = rebuilt.lock();
        assert!(current.running);
        assert_eq!((current.starts, current.stops), (2, 1));
    }

    let requests = f.publication._docker.received_requests().await.unwrap();
    let mutations = requests[offset..]
        .iter()
        .filter(|request| request.method.as_str() != "GET")
        .collect::<Vec<_>>();
    assert_eq!(
        mutations
            .iter()
            .filter(|request| request.method.as_str() == "DELETE")
            .count(),
        2
    );
    for request in mutations {
        let path = request.url.path();
        let retirement = f.clients[1..].iter().any(|client| {
            (request.method.as_str() == "DELETE"
                && path.ends_with(&format!("/containers/{}", client.id)))
                || (request.method.as_str() == "POST"
                    && path.ends_with(&format!("/containers/{}/stop", client.id)))
        });
        let bootstrap = request.method.as_str() == "POST"
            && (path.ends_with("/containers/create")
                || path.ends_with(&format!("/containers/{id}/start"))
                || path.ends_with(&format!("/containers/{id}/stop")));
        assert!(
            retirement || bootstrap,
            "delete mutated the prefix, server or an unrelated container: {}",
            request.url
        );
        if request.method.as_str() == "DELETE" {
            assert!(!request
                .url
                .query_pairs()
                .any(|(key, value)| key == "force" && value == "true"));
        }
    }

    // A fresh real convergence must neither replay retirement nor resume a stale
    // bootstrap. Keep the engine list/name responses live for this second call.
    let offset = requests.len();
    let again = f.service.converge().await.unwrap();
    let status = retirement_operation_status(&f.service, again).await;
    assert!(
        matches!(status, OperationStatus::Completed),
        "completed middle delete left stale work: {status:?}"
    );
    assert!(matches!(
        f.service.operations().poll(op.0),
        Some(OperationStatus::Completed)
    ));
    assert!(!f.service.converging.load(Ordering::Acquire));
    assert!(!crate::headless::service::b1_retirement_pending(d).unwrap());
    assert_eq!(b1::read_view(d, 1).unwrap().as_ref(), Some(&prefix));
    assert_eq!(b1::read_view(d, 2).unwrap().as_ref(), Some(&suffix));
    assert!(
        f.publication._docker.received_requests().await.unwrap()[offset..]
            .iter()
            .all(|request| request.method.as_str() == "GET"),
        "convergence replayed a completed engine mutation"
    );
}
