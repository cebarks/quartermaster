#![allow(clippy::unwrap_used)]
use super::*;

#[test]
fn fika_edit_worker_retains_publication_leases_after_cancellation() {
    crate::headless::exclusions::test_support::run(
        "fika::config::edit::tests::fika_edit_worker_retains_publication_leases_after_cancellation",
        "bootstrap-fika-worker",
        |f| async move {
            let path = f
                .dirs
                .mod_overlay()
                .join("SPT_Runtime/user/mods/fika-server/assets/configs/fika.jsonc");
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(
                &path,
                "// preserve this comment\n{\"headless\":{\"profiles\":{\"amount\":0}}}",
            )
            .unwrap();
            let config = Config {
                server_container: Some("spt-server".into()),
                ..Default::default()
            };
            let transition = server_transition::acquire(&f.dirs).await.unwrap();
            let guards = crate::headless::exclusions::lifecycle::acquire_all(&f.dirs).unwrap();
            let permit = prepare_fika_edit(
                transition.clone(),
                &config,
                &f.dirs,
                Some(&f.manager),
                None,
                Some(&guards),
            )
            .await
            .unwrap();
            assert!(
                permit.prepared_update().is_some(),
                "shared target did not prepare publication"
            );
            let (entered, entering) = tokio::sync::oneshot::channel();
            let (release, blocked) = std::sync::mpsc::channel();
            let (finished, finishing) = tokio::sync::oneshot::channel();
            let dirs = f.dirs.clone();
            let worker = tokio::task::spawn_blocking(move || {
                entered.send(()).unwrap();
                blocked.recv().unwrap();
                let result = (|| {
                    let path = permit.path(&dirs)?;
                    let cst = crate::fika::config::read_fika_cst(&path)?;
                    crate::fika::config::set_headless_amount(&cst, 3);
                    permit.write(&dirs, &cst)
                })();
                drop(permit);
                finished.send(result).unwrap();
            });
            tokio::time::timeout(std::time::Duration::from_secs(5), entering)
                .await
                .unwrap()
                .unwrap();
            // A cancelled caller drops its worker handle and all other authority.
            drop(worker);
            drop(guards);
            drop(transition);
            let installation_held =
                server_transition::TransitionGuard::try_acquire(&f.dirs).is_err();
            let clients_held = (1..=crate::config::MAX_HEADLESS_CLIENTS).all(|client| {
                crate::headless::exclusions::PolicyOperationGuard::acquire(&f.dirs, client).is_err()
            });
            release.send(()).unwrap();
            assert!(
                installation_held && clients_held,
                "cancelled CST worker lost retained publication leases"
            );
            tokio::time::timeout(std::time::Duration::from_secs(5), finishing)
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            let content = std::fs::read_to_string(&path).unwrap();
            let value = jsonc_parser::parse_to_serde_value(&content, &Default::default())
                .unwrap()
                .unwrap();
            assert_eq!(value["headless"]["profiles"]["amount"], 3);
            assert!(content.contains("// preserve this comment"));
            server_transition::TransitionGuard::try_acquire(&f.dirs).unwrap();
        },
    );
}

#[test]
fn fika_edit_revalidates_private_target_before_writing() {
    crate::headless::exclusions::test_support::run(
        "fika::config::edit::tests::fika_edit_revalidates_private_target_before_writing",
        "bootstrap-fika-target-change",
        |f| async move {
            let relative = "SPT_Runtime/user/mods/fika-server/assets/configs/fika.jsonc";
            let private = f.dirs.runtime_upper().join(relative);
            let shared = f.dirs.mod_overlay().join(relative);
            let original = "// lower comment\n{\"headless\":{\"profiles\":{\"amount\":0}}}";
            for path in [&private, &shared] {
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                std::fs::write(path, original).unwrap();
            }
            let config = Config {
                server_container: Some("spt-server".into()),
                ..Default::default()
            };
            let transition = server_transition::acquire(&f.dirs).await.unwrap();
            let permit =
                prepare_fika_edit(transition, &config, &f.dirs, Some(&f.manager), None, None)
                    .await
                    .unwrap();
            assert!(permit.prepared_update().is_none());
            let dirs = f.dirs.clone();
            tokio::task::spawn_blocking(move || {
                let path = permit.path(&dirs).unwrap();
                let cst = crate::fika::config::read_fika_cst(&path).unwrap();
                crate::fika::config::set_headless_amount(&cst, 5);
                // Simulate a namespace change after the CST read, before persist.
                std::fs::remove_file(private).unwrap();
                assert!(
                    permit.write(&dirs, &cst).is_err(),
                    "private permit silently followed a new publication target"
                );
            })
            .await
            .unwrap();
            assert_eq!(std::fs::read_to_string(shared).unwrap(), original);
        },
    );
}

#[test]
fn legacy_fika_edit_requires_stopped_publication_for_each_runtime_layout() {
    for layout in [
        crate::spt::layout::RuntimeLayout::Current,
        crate::spt::layout::RuntimeLayout::Legacy,
    ] {
        let case = format!("bootstrap-fika-legacy-stopped-{}", layout.directory());
        crate::headless::exclusions::test_support::run(
            "fika::config::edit::tests::legacy_fika_edit_requires_stopped_publication_for_each_runtime_layout",
            &case,
            move |f| async move {
                let dirs = QumaDirs::from_legacy(f.dirs.root.clone());
                let runtime = layout.directory();
                std::fs::create_dir_all(dirs.root.join(runtime).join("SPT_Data/configs")).unwrap();
                std::fs::write(dirs.root.join(runtime).join("SPT.Server.deps.json"), b"{}")
                    .unwrap();
                std::fs::write(
                    dirs.root.join(runtime).join("SPT_Data/configs/core.json"),
                    b"{}",
                )
                .unwrap();
                let path = dirs
                    .root
                    .join(runtime)
                    .join("user/mods/fika-server/assets/configs/fika.jsonc");
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                std::fs::write(
                    &path,
                    "// legacy comment\n{\"headless\":{\"profiles\":{\"amount\":0}}}",
                )
                .unwrap();
                let config = Config {
                    server_container: Some("spt-server".into()),
                    ..Default::default()
                };
                let transition = server_transition::acquire(&dirs).await.unwrap();
                let permit =
                    prepare_fika_edit(transition, &config, &dirs, Some(&f.manager), None, None)
                        .await
                        .unwrap();
                assert!(
                    permit.prepared_update().is_some(),
                    "legacy file was treated as private runtime upper"
                );
                let held_dirs = dirs.clone();
                tokio::task::spawn_blocking(move || {
                    let target = permit.path(&held_dirs).unwrap();
                    let cst = crate::fika::config::read_fika_cst(&target).unwrap();
                    crate::fika::config::set_headless_amount(&cst, 2);
                    permit.write(&held_dirs, &cst).unwrap();
                })
                .await
                .unwrap();
                let content = std::fs::read_to_string(path).unwrap();
                let value = jsonc_parser::parse_to_serde_value(&content, &Default::default())
                    .unwrap()
                    .unwrap();
                assert_eq!(value["headless"]["profiles"]["amount"], 2);
                assert!(content.contains("// legacy comment"));
            },
        );
    }
}
