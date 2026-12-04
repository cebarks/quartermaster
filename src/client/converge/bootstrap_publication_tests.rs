//! External metadata/download are local HTTP mocks; publication/lifecycle are real.
#![allow(clippy::unwrap_used)]
use super::*;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const DLL: &str = "BepInEx/plugins/Fika/Fika.Headless.dll";
const MARKER: &str = ".fika-headless-version";

fn archive(entries: &[(&str, &[u8])]) -> Vec<u8> {
    use std::io::Write;
    let mut zip = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    for (name, bytes) in entries {
        zip.start_file(*name, zip::write::SimpleFileOptions::default())
            .unwrap();
        zip.write_all(bytes).unwrap();
    }
    zip.finish().unwrap().into_inner()
}

async fn metadata(bytes: Vec<u8>, downloads: u64) -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("GET")).and(path("/latest"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "tag_name":"latest", "assets":[{"browser_download_url":format!("{}/archive.zip",server.uri())}]
        }))).expect(1).mount(&server).await;
    Mock::given(method("GET"))
        .and(path("/archive.zip"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(bytes))
        .expect(downloads)
        .mount(&server)
        .await;
    server
}

fn seed_installed(dirs: &QumaDirs, tag: &str) {
    let dll = dirs.mod_overlay().join(DLL);
    std::fs::create_dir_all(dll.parent().unwrap()).unwrap();
    std::fs::write(dll, b"old DLL").unwrap();
    std::fs::write(dirs.mod_overlay().join(MARKER), tag).unwrap();
}

#[test]
fn current_bootstrap_does_not_prepare_or_write_with_live_consumers() {
    for case in [
        "bootstrap-current-server-live",
        "bootstrap-current-headless-live",
    ] {
        crate::headless::exclusions::test_support::run(
            "client::converge::bootstrap_publication_tests::current_bootstrap_does_not_prepare_or_write_with_live_consumers",
            case,
            |f| async move {
                seed_installed(&f.dirs, "latest\n");
                let marker = f.dirs.mod_overlay().join(MARKER);
                let time = std::time::UNIX_EPOCH + std::time::Duration::from_secs(12345);
                std::fs::File::options()
                    .write(true)
                    .open(&marker)
                    .unwrap()
                    .set_times(std::fs::FileTimes::new().set_modified(time))
                    .unwrap();
                let server = metadata(archive(&[(DLL, b"new DLL")]), 0).await;
                let config = Config {
                    server_container: Some("spt-server".into()),
                    ..Default::default()
                };
                let hc = HeadlessConfig::default();
                let spt = SptClient::new("127.0.0.1", 1).unwrap();
                let forge = ForgeClient::new().unwrap();
                let flag = Default::default();
                let ctx = ConvergeContext {
                    container_mgr: &f.manager,
                    headless_config: &hc,
                    config: &config,
                    dirs: &f.dirs,
                    spt_client: &spt,
                    forge: &forge,
                    converging: &flag,
                    db: &f.db,
                };
                let transition = crate::server_transition::acquire(&f.dirs).await.unwrap();
                let guards = crate::headless::exclusions::lifecycle::acquire_all(&f.dirs).unwrap();
                let prepared = ensure_fika_headless_at(
                    &ctx,
                    &guards,
                    &transition,
                    &format!("{}/latest", server.uri()),
                )
                .await
                .unwrap();
                assert!(prepared.is_none());
                assert_eq!(
                    std::fs::read(f.dirs.mod_overlay().join(DLL)).unwrap(),
                    b"old DLL"
                );
                assert_eq!(std::fs::read(&marker).unwrap(), b"latest\n");
                assert_eq!(std::fs::metadata(marker).unwrap().modified().unwrap(), time);
                assert!(
                    !f.dirs.staging_dir().exists(),
                    "current bootstrap created staging"
                );
            },
        );
    }
}

#[test]
fn required_bootstrap_refuses_running_or_unknown_consumers_before_download() {
    for case in [
        "bootstrap-missing-server-live",
        "bootstrap-outdated-server-live",
        "bootstrap-missing-headless-live",
        "bootstrap-outdated-headless-live",
        "bootstrap-unknown-consumer",
    ] {
        crate::headless::exclusions::test_support::run(
            "client::converge::bootstrap_publication_tests::required_bootstrap_refuses_running_or_unknown_consumers_before_download",
            case,
            |f| async move {
                if std::env::var("QUMA_TASK2_CASE")
                    .unwrap()
                    .contains("outdated")
                {
                    seed_installed(&f.dirs, "old");
                }
                let before =
                    [DLL, MARKER].map(|p| std::fs::read(f.dirs.mod_overlay().join(p)).ok());
                let server = metadata(archive(&[(DLL, b"new DLL")]), 0).await;
                let config = Config {
                    server_container: Some("spt-server".into()),
                    ..Default::default()
                };
                let hc = HeadlessConfig::default();
                let spt = SptClient::new("127.0.0.1", 1).unwrap();
                let forge = ForgeClient::new().unwrap();
                let flag = Default::default();
                let ctx = ConvergeContext {
                    container_mgr: &f.manager,
                    headless_config: &hc,
                    config: &config,
                    dirs: &f.dirs,
                    spt_client: &spt,
                    forge: &forge,
                    converging: &flag,
                    db: &f.db,
                };
                let transition = crate::server_transition::acquire(&f.dirs).await.unwrap();
                let guards = crate::headless::exclusions::lifecycle::acquire_all(&f.dirs).unwrap();
                let result = ensure_fika_headless_at(
                    &ctx,
                    &guards,
                    &transition,
                    &format!("{}/latest", server.uri()),
                )
                .await;
                assert_eq!(
                    [DLL, MARKER].map(|p| std::fs::read(f.dirs.mod_overlay().join(p)).ok()),
                    before,
                    "refused publication mutated DLL/marker"
                );
                let error = result
                    .err()
                    .expect("publication allowed with running/unknown consumer");
                let message = format!("{error:#}");
                assert!(
                    message.contains("stop SPT") && message.contains("headless"),
                    "missing actionable guidance: {message}"
                );
                assert!(
                    !f.dirs.staging_dir().exists(),
                    "refused publication staged/downloaded bytes"
                );
            },
        );
    }
}

#[test]
fn staged_bootstrap_validates_every_path_and_marker_before_publication() {
    for case in [
        "bootstrap-shadow-file",
        "bootstrap-shadow-marker",
        "bootstrap-partial-extraction",
    ] {
        crate::headless::exclusions::test_support::run(
            "client::converge::bootstrap_publication_tests::staged_bootstrap_validates_every_path_and_marker_before_publication",
            case,
            |f| async move {
                seed_installed(&f.dirs, "old");
                let case = std::env::var("QUMA_TASK2_CASE").unwrap();
                let extra = if case == "bootstrap-partial-extraction" {
                    "../escape"
                } else {
                    "BepInEx/plugins/Other.dll"
                };
                let shadow = if case == "bootstrap-shadow-marker" {
                    MARKER
                } else {
                    extra
                };
                if case != "bootstrap-partial-extraction" {
                    let private = f.dirs.headless_upper(1).join(shadow);
                    std::fs::create_dir_all(private.parent().unwrap()).unwrap();
                    std::fs::write(private, b"user owned").unwrap();
                }
                let server = metadata(archive(&[(DLL, b"new DLL"), (extra, b"other")]), 1).await;
                let config = Config {
                    server_container: Some("spt-server".into()),
                    ..Default::default()
                };
                let hc = HeadlessConfig::default();
                let spt = SptClient::new("127.0.0.1", 1).unwrap();
                let forge = ForgeClient::new().unwrap();
                let flag = Default::default();
                let ctx = ConvergeContext {
                    container_mgr: &f.manager,
                    headless_config: &hc,
                    config: &config,
                    dirs: &f.dirs,
                    spt_client: &spt,
                    forge: &forge,
                    converging: &flag,
                    db: &f.db,
                };
                let transition = crate::server_transition::acquire(&f.dirs).await.unwrap();
                let guards = crate::headless::exclusions::lifecycle::acquire_all(&f.dirs).unwrap();
                let result = ensure_fika_headless_at(
                    &ctx,
                    &guards,
                    &transition,
                    &format!("{}/latest", server.uri()),
                )
                .await;
                assert_eq!(
                    std::fs::read(f.dirs.mod_overlay().join(DLL)).unwrap(),
                    b"old DLL",
                    "staging failure leaked partial DLL publication"
                );
                assert_eq!(
                    std::fs::read(f.dirs.mod_overlay().join(MARKER)).unwrap(),
                    b"old"
                );
                assert!(
                    !f.dirs
                        .mod_overlay()
                        .join("BepInEx/plugins/Other.dll")
                        .exists()
                );
                assert!(
                    result.is_err(),
                    "private shadow path/marker or bad archive accepted"
                );
                if case != "bootstrap-partial-extraction" {
                    assert_eq!(
                        std::fs::read(f.dirs.headless_upper(1).join(shadow)).unwrap(),
                        b"user owned"
                    );
                }
            },
        );
    }
}

#[test]
fn stopped_bootstrap_remounts_server_before_readiness_profiles_and_first_boot() {
    crate::headless::exclusions::test_support::run(
        "client::converge::bootstrap_publication_tests::stopped_bootstrap_remounts_server_before_readiness_profiles_and_first_boot",
        "bootstrap-first-boot",
        |f| async move {
            let fika = f
                .dirs
                .mod_overlay()
                .join("SPT_Runtime/user/mods/fika-server/assets/configs/fika.jsonc");
            std::fs::create_dir_all(fika.parent().unwrap()).unwrap();
            std::fs::create_dir_all(&f.dirs.spt_server).unwrap();
            std::fs::write(
                fika,
                include_str!("../../../tests/fixtures/fika-2.4.2.jsonc"),
            )
            .unwrap();
            let server = metadata(archive(&[(DLL, b"new DLL")]), 1).await;
            let ready_dirs = f.dirs.clone();
            Mock::given(method("GET"))
                .and(path("/launcher/v2/mods"))
                .respond_with(move |_: &wiremock::Request| {
                    assert!(ready_dirs.spt_overlay().is_mounted().unwrap());
                    assert!(
                        ready_dirs
                            .spt_runtime()
                            .join("SPT_Runtime/user/profiles/profile.json")
                            .is_file()
                    );
                    std::fs::write(ready_dirs.root.join("server-ready"), b"ready").unwrap();
                    ResponseTemplate::new(200).set_body_json(serde_json::json!({"Response":{}}))
                })
                .expect(1)
                .mount(&server)
                .await;
            let config = Config {
                server_container: Some("spt-server".into()),
                ..Default::default()
            };
            let hc = HeadlessConfig::default();
            let spt = crate::spt::server::test_client(server.uri()).unwrap();
            let forge = ForgeClient::new().unwrap();
            let flag = Default::default();
            let ctx = ConvergeContext {
                container_mgr: &f.manager,
                headless_config: &hc,
                config: &config,
                dirs: &f.dirs,
                spt_client: &spt,
                forge: &forge,
                converging: &flag,
                db: &f.db,
            };
            let transition = crate::server_transition::acquire(&f.dirs).await.unwrap();
            let guards = crate::headless::exclusions::lifecycle::acquire_all(&f.dirs).unwrap();
            let prepared = ensure_fika_headless_at(
                &ctx,
                &guards,
                &transition,
                &format!("{}/latest", server.uri()),
            )
            .await
            .unwrap();
            assert!(
                prepared.is_some(),
                "required publication did not retain server preparation"
            );
            ensure_clients(
                &ctx,
                0,
                1,
                false,
                &NumaTopology::empty(),
                None,
                &guards,
                &transition,
                prepared,
            )
            .await
            .unwrap();
            assert_eq!(
                std::fs::read(f.dirs.mod_overlay().join(MARKER)).unwrap(),
                b"latest"
            );
            assert!(!f.dirs.headless_base.join(DLL).exists());
        },
    );
}

#[test]
fn private_scale_restart_allows_live_headless_and_remounts_before_start() {
    crate::headless::exclusions::test_support::run(
        "client::converge::bootstrap_publication_tests::private_scale_restart_allows_live_headless_and_remounts_before_start",
        "scale-private-live",
        |f| async move {
            let relative = "SPT_Runtime/user/mods/fika-server/assets/configs/fika.jsonc";
            let private = f.dirs.runtime_upper().join(relative);
            let shared = f.dirs.mod_overlay().join(relative);
            let document = include_str!("../../../tests/fixtures/fika-2.4.2.jsonc");
            for path in [&private, &shared] {
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                std::fs::write(path, format!("// retained config comment\n{document}")).unwrap();
            }
            std::fs::create_dir_all(&f.dirs.spt_server).unwrap();
            seed_installed(&f.dirs, "latest");
            std::fs::write(f.dirs.mod_overlay().join(DLL), b"new DLL").unwrap();
            let before = std::fs::read(&shared).unwrap();
            f.dirs.spt_overlay().mount().unwrap();
            let server = MockServer::start().await;
            let ready_dirs = f.dirs.clone();
            Mock::given(method("GET"))
                .and(path("/launcher/v2/mods"))
                .respond_with(move |_: &wiremock::Request| {
                    assert!(ready_dirs.spt_overlay().is_mounted().unwrap());
                    std::fs::write(ready_dirs.root.join("server-ready"), b"ready").unwrap();
                    ResponseTemplate::new(200).set_body_json(serde_json::json!({"Response":{}}))
                })
                .expect(1)
                .mount(&server)
                .await;
            let config = Config {
                server_container: Some("spt-server".into()),
                ..Default::default()
            };
            let hc = HeadlessConfig::default();
            let spt = crate::spt::server::test_client(server.uri()).unwrap();
            let forge = ForgeClient::new().unwrap();
            let flag = Default::default();
            let ctx = ConvergeContext {
                container_mgr: &f.manager,
                headless_config: &hc,
                config: &config,
                dirs: &f.dirs,
                spt_client: &spt,
                forge: &forge,
                converging: &flag,
                db: &f.db,
            };
            let transition = crate::server_transition::acquire(&f.dirs).await.unwrap();
            let guards = crate::headless::exclusions::lifecycle::acquire_all(&f.dirs).unwrap();
            ensure_clients(
                &ctx,
                1,
                1,
                false,
                &NumaTopology::empty(),
                None,
                &guards,
                &transition,
                None,
            )
            .await
            .unwrap();
            assert_eq!(
                std::fs::read(&shared).unwrap(),
                before,
                "private scale changed shared configuration"
            );
            assert_eq!(
                crate::fika::config::read_fika_config(&private)
                    .unwrap()
                    .headless
                    .profiles
                    .amount,
                1
            );
            assert!(
                std::fs::read_to_string(private)
                    .unwrap()
                    .contains("// retained config comment")
            );
            assert!(!f.dirs.headless_base.join(DLL).exists());
        },
    );
}

#[test]
fn private_scale_down_uses_stopped_preparation_and_server_remount() {
    crate::headless::exclusions::test_support::run(
        "client::converge::bootstrap_publication_tests::private_scale_down_uses_stopped_preparation_and_server_remount",
        "scale-down-private",
        |f| async move {
            let private = f
                .dirs
                .runtime_upper()
                .join("SPT_Runtime/user/mods/fika-server/assets/configs/fika.jsonc");
            std::fs::create_dir_all(private.parent().unwrap()).unwrap();
            std::fs::create_dir_all(&f.dirs.spt_server).unwrap();
            std::fs::write(
                &private,
                include_str!("../../../tests/fixtures/fika-2.4.2.jsonc"),
            )
            .unwrap();
            f.dirs.spt_overlay().mount().unwrap();
            let server = MockServer::start().await;
            let ready_dirs = f.dirs.clone();
            Mock::given(method("GET"))
                .and(path("/launcher/v2/mods"))
                .respond_with(move |_: &wiremock::Request| {
                    assert!(ready_dirs.spt_overlay().is_mounted().unwrap());
                    ResponseTemplate::new(200).set_body_json(serde_json::json!({"Response":{}}))
                })
                .expect(1)
                .mount(&server)
                .await;
            let config = Config {
                server_container: Some("spt-server".into()),
                ..Default::default()
            };
            let hc = HeadlessConfig::default();
            let spt = crate::spt::server::test_client(server.uri()).unwrap();
            let forge = ForgeClient::new().unwrap();
            let flag = Default::default();
            let ctx = ConvergeContext {
                container_mgr: &f.manager,
                headless_config: &hc,
                config: &config,
                dirs: &f.dirs,
                spt_client: &spt,
                forge: &forge,
                converging: &flag,
                db: &f.db,
            };
            let transition = crate::server_transition::acquire(&f.dirs).await.unwrap();
            let guards = crate::headless::exclusions::lifecycle::acquire_all(&f.dirs).unwrap();
            remove_excess_clients(&ctx, 1, 0, &guards, &transition, None)
                .await
                .unwrap();
            assert!(!f.dirs.headless_overlay(1).exists());
            assert_eq!(
                crate::fika::config::read_fika_config(&private)
                    .unwrap()
                    .headless
                    .profiles
                    .amount,
                0
            );
        },
    );
}
