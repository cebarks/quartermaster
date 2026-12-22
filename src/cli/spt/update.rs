use anyhow::{Context, Result};
use std::{
    collections::BTreeSet,
    io::Read,
    path::{Path, PathBuf},
};

use crate::{
    db::Database,
    dirs::QumaDirs,
    headless::publication::*,
    spt::releases::{DownloadedRelease, SptRelease},
};

pub(super) fn verify_managed_server(
    info: &bollard::models::ContainerInspectResponse,
    dirs: &QumaDirs,
) -> Result<String> {
    let labels = info
        .config
        .as_ref()
        .and_then(|config| config.labels.as_ref());
    anyhow::ensure!(
        labels
            .and_then(|labels| labels.get("managed-by"))
            .is_some_and(|role| role == "quma"),
        "configured server is not managed by Quartermaster"
    );
    crate::headless::provisioning::inventory::verify_server_binding(info, dirs)?;
    info.id
        .as_deref()
        .filter(|id| id.len() == 64 && id.bytes().all(|byte| byte.is_ascii_hexdigit()))
        .map(str::to_owned)
        .context("managed server inspection lacks a full container ID")
}

pub(super) fn classify_managed_state(status: Option<&str>, running: Option<bool>) -> Result<bool> {
    match status {
        Some("running") if running == Some(true) => Ok(true),
        Some("exited" | "created" | "dead") if running != Some(true) => Ok(false),
        _ => anyhow::bail!("managed server state is unknown; refusing SPT update"),
    }
}

pub(super) struct StagedRelease {
    owner: tempfile::TempDir,
    layout: crate::spt::layout::RuntimeLayout,
    targets: Vec<(String, PathBuf)>,
}

pub(super) fn stage_release(
    dirs: &QumaDirs,
    release: &SptRelease,
    downloaded: &DownloadedRelease,
) -> Result<StagedRelease> {
    let owner = crate::ops::staging_tempdir(dirs)?;
    downloaded.extract_staged(&dirs.spt_server, owner.path())?;
    let stage_scope = crate::spt::scoped::ScopedDir::open(owner.path())?;
    stage_scope.sync_tree()?;
    let layout = crate::spt::layout::detect_layout(owner.path())?;
    anyhow::ensure!(
        layout == crate::spt::layout::detect_layout(&dirs.spt_server)?,
        "staged SPT release runtime layout does not match the installed runtime"
    );
    verify_release_markers(&stage_scope, layout, release)?;
    let mut targets = Vec::new();
    collect_release_files(owner.path(), owner.path(), &mut targets)?;
    anyhow::ensure!(!targets.is_empty(), "SPT release archive contains no files");
    let runtime_prefix = format!("{}/", layout.directory());
    anyhow::ensure!(
        targets
            .iter()
            .all(|(path, _)| path.starts_with(&runtime_prefix)),
        "SPT release contains a path outside the detected runtime directory"
    );
    Ok(StagedRelease {
        owner,
        layout,
        targets,
    })
}

pub(super) fn validate_staged_release(
    dirs: &QumaDirs,
    db: &Database,
    staged: &StagedRelease,
) -> Result<()> {
    let layer = if dirs.is_legacy() {
        SourceLayer::ModOverlay
    } else {
        SourceLayer::Installed
    };
    let target_paths: Vec<PathBuf> = staged
        .targets
        .iter()
        .map(|(path, _)| crate::spt::scoped::relative_path(path))
        .collect::<Result<_>>()?;
    reject_owned_claims(db, &target_paths)?;
    reject_control_paths(&target_paths)?;
    for (relative, _) in &staged.targets {
        preflight_target_layers(dirs, layer.clone(), relative)?;
    }
    Ok(())
}

#[cfg(test)]
pub(super) async fn apply_release_under_prepared(
    dirs: &QumaDirs,
    db: &Database,
    release: &SptRelease,
    downloaded: &DownloadedRelease,
    prepared: &crate::server_transition::PreparedUpdate,
) -> Result<()> {
    let staged = stage_release(dirs, release, downloaded)?;
    validate_staged_release(dirs, db, &staged)?;
    apply_staged_release_under_prepared(dirs, db, release, staged, prepared).await
}

pub(super) async fn apply_staged_release_under_prepared(
    dirs: &QumaDirs,
    db: &Database,
    release: &SptRelease,
    staged: StagedRelease,
    prepared: &crate::server_transition::PreparedUpdate,
) -> Result<()> {
    apply_release_with_failure_hook(dirs, db, release, staged, prepared, |_| Ok(())).await
}

async fn apply_release_with_failure_hook(
    dirs: &QumaDirs,
    db: &Database,
    release: &SptRelease,
    staged: StagedRelease,
    prepared: &crate::server_transition::PreparedUpdate,
    mut after_file: impl FnMut(usize) -> Result<()>,
) -> Result<()> {
    prepared.validate(dirs)?;
    let stage_owner = staged.owner;
    let layout = staged.layout;
    let targets = staged.targets;
    let stage_scope = crate::spt::scoped::ScopedDir::open(stage_owner.path())?;
    let layer = if dirs.is_legacy() {
        SourceLayer::ModOverlay
    } else {
        SourceLayer::Installed
    };

    let mut before = Vec::with_capacity(targets.len());
    let mut affected = Vec::with_capacity(targets.len());
    for (relative, _) in &targets {
        preflight_target_layers(dirs, layer.clone(), relative)?;
        affected.push(source_fact_from_staged_file(
            stage_owner.path(),
            relative,
            layer.clone(),
        )?);
        let live = dirs.spt_server.join(relative);
        before.push(match std::fs::symlink_metadata(&live) {
            Ok(_) => source_fact_from_file_at_layer(dirs, layer.clone(), relative)?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                source_fact_absent(relative)
            }
            Err(error) => return Err(error.into()),
        });
    }

    prepared.validate(dirs)?;
    let intent = WriteIntent::new(
        format!("spt-update-{:032x}", rand::random::<u128>()),
        None,
        affected,
        Some(BootFence::Stopped),
    )
    .with_before(before.clone())
    .with_metadata(MetadataEvidence::new(
        MetadataState::Unrelated,
        MetadataState::Unrelated,
    ));
    let transition = prepared.transition_guard();
    let write = PublicationWrite::begin(dirs, db, transition, intent)?;
    let destination = crate::spt::scoped::ScopedDir::open(&dirs.spt_server)?;
    let mut affected_parents = BTreeSet::new();

    for (index, (relative, _)) in targets.iter().enumerate() {
        prepared.validate(dirs)?;
        preflight_target_layers(dirs, layer.clone(), relative)?;
        verify_source_facts(dirs, std::slice::from_ref(&before[index]))?;
        let path = Path::new(relative);
        let parent = path.parent().context("release file has no parent")?;
        if !parent.as_os_str().is_empty() {
            destination.create_dir_all(parent)?;
            let runtime_root = Path::new(layout.directory());
            let mut directory = parent;
            loop {
                affected_parents.insert(directory.to_path_buf());
                if directory == runtime_root {
                    break;
                }
                directory = directory
                    .parent()
                    .context("release path escaped runtime root")?;
                anyhow::ensure!(
                    directory.starts_with(runtime_root),
                    "release path escaped runtime root"
                );
            }
        }
        let mut source = stage_scope.read_file_no_alias(path)?;
        let mut bytes = Vec::new();
        source.read_to_end(&mut bytes)?;
        if before[index].present {
            destination.replace_file(path, &bytes)?;
        } else {
            let mut target = destination.create_new_file(path)?;
            std::io::Write::write_all(&mut target, &bytes)?;
            target.sync_all()?;
        }
        after_file(index + 1)?;
    }
    for parent in affected_parents {
        destination.child(&parent)?.sync_all()?;
    }
    verify_release_markers(&destination, layout, release)?;
    write.seal(db, transition)?;
    Ok(())
}

fn reject_owned_claims(db: &Database, targets: &[PathBuf]) -> Result<()> {
    for file in db.get_all_tracked_files()? {
        if file.mod_id.is_none() && file.addon_id.is_none() {
            continue;
        }
        let claimed = crate::spt::scoped::relative_path(&file.file_path)?;
        if targets
            .iter()
            .any(|target| target.starts_with(&claimed) || claimed.starts_with(target))
        {
            anyhow::bail!(
                "SPT release path conflicts with installed mod/addon ownership: {}",
                file.file_path
            );
        }
    }
    Ok(())
}

fn reject_control_paths(targets: &[PathBuf]) -> Result<()> {
    for target in targets {
        let name = target
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("");
        let lower = name.to_ascii_lowercase();
        anyhow::ensure!(
            !lower.ends_with(".db")
                && !lower.ends_with(".sqlite")
                && !lower.ends_with(".sqlite3")
                && !lower.ends_with("-wal")
                && !lower.ends_with("-shm")
                && !lower.ends_with("-journal"),
            "SPT release targets protected database/control path {}",
            target.display()
        );
    }
    Ok(())
}

fn preflight_target_layers(dirs: &QumaDirs, selected: SourceLayer, relative: &str) -> Result<()> {
    use std::os::unix::fs::MetadataExt;
    let selected_root = match selected {
        SourceLayer::ModOverlay => dirs.mod_overlay(),
        SourceLayer::Installed => dirs.spt_server.clone(),
        _ => anyhow::bail!("unsupported SPT publication layer"),
    };
    let layers = [
        (SourceLayer::Disabled, dirs.disabled_dir()),
        (SourceLayer::RuntimeUpper, dirs.runtime_upper()),
        (SourceLayer::ModOverlay, dirs.mod_overlay()),
        (SourceLayer::Installed, dirs.spt_server.clone()),
    ];
    let parent = Path::new(relative)
        .parent()
        .context("release target has no parent")?;
    let mut visited = BTreeSet::new();
    for (_, root) in layers {
        if !visited.insert(root.clone()) {
            continue;
        }
        let root_meta = match std::fs::symlink_metadata(&root) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error.into()),
        };
        anyhow::ensure!(
            root_meta.is_dir() && !root_meta.file_type().is_symlink(),
            "unsafe source layer root {}",
            root.display()
        );
        let scope = crate::spt::scoped::ScopedDir::open(&root)?;
        scope.require_unaliased_directories(parent)?;
        let path = root.join(relative);
        let metadata = match std::fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error.into()),
        };
        anyhow::ensure!(
            root == selected_root,
            "SPT release target is present in a conflicting layer: {relative}"
        );
        anyhow::ensure!(
            metadata.is_file() && !metadata.file_type().is_symlink(),
            "SPT release target is not an exact regular file: {relative}"
        );
        anyhow::ensure!(
            metadata.nlink() == 1,
            "SPT release target has hard-link aliases: {relative}"
        );
        for control_path in [
            dirs.db_path(),
            dirs.db_path().with_extension("db-wal"),
            dirs.db_path().with_extension("db-shm"),
            dirs.db_path().with_extension("db-journal"),
        ] {
            match std::fs::metadata(control_path) {
                Ok(control)
                    if control.dev() == metadata.dev() && control.ino() == metadata.ino() =>
                {
                    anyhow::bail!("SPT release target aliases a protected SQLite file: {relative}");
                }
                Ok(_) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
        }
    }
    Ok(())
}

fn verify_release_markers(
    root: &crate::spt::scoped::ScopedDir,
    layout: crate::spt::layout::RuntimeLayout,
    release: &SptRelease,
) -> Result<()> {
    let deps_path = Path::new(layout.directory()).join("SPT.Server.deps.json");
    let core_path = Path::new(layout.directory()).join("SPT_Data/configs/core.json");
    let deps = read_scoped_json(root, &deps_path)?;
    let core = read_scoped_json(root, &core_path)?;
    let server_version = deps
        .get("libraries")
        .and_then(serde_json::Value::as_object)
        .and_then(|libraries| {
            libraries
                .keys()
                .find_map(|key| key.strip_prefix("SPT.Server/"))
        })
        .map(|version| version.split('-').next().unwrap_or(version))
        .context("SPT.Server.deps.json has no SPT.Server version")?;
    let eft_version = core
        .get("compatibleTarkovVersion")
        .or_else(|| core.get("compatible_tarkov_version"))
        .and_then(serde_json::Value::as_str)
        .context("core.json has no compatibleTarkovVersion")?;
    let eft_build = eft_version.rsplit(['-', '.']).next().unwrap_or(eft_version);
    anyhow::ensure!(
        server_version == release.version,
        "staged SPT version {server_version} does not match selected release {}",
        release.version
    );
    anyhow::ensure!(
        !release.eft_version.is_empty() && eft_build == release.eft_version,
        "staged EFT build {eft_build} does not match selected release EFT {}",
        release.eft_version
    );
    Ok(())
}

fn read_scoped_json(
    root: &crate::spt::scoped::ScopedDir,
    path: &Path,
) -> Result<serde_json::Value> {
    let mut file = root.read_file_no_alias(path)?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    serde_json::from_slice(&bytes)
        .with_context(|| format!("invalid JSON marker {}", path.display()))
}

fn collect_release_files(
    root: &Path,
    current: &Path,
    output: &mut Vec<(String, PathBuf)>,
) -> Result<()> {
    for entry in std::fs::read_dir(current)? {
        let entry = entry?;
        let path = entry.path();
        let metadata = std::fs::symlink_metadata(&path)?;
        anyhow::ensure!(
            !metadata.file_type().is_symlink() && (metadata.is_dir() || metadata.is_file()),
            "staged SPT release contains an unsupported filesystem object"
        );
        if metadata.is_dir() {
            collect_release_files(root, &path, output)?;
        } else {
            let relative = path
                .strip_prefix(root)?
                .to_str()
                .context("release archive path is not valid UTF-8")?
                .to_owned();
            output.push((relative, path));
        }
    }
    if current == root {
        output.sort_by(|a, b| a.0.cmp(&b.0));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn markers(runtime: &str, version: &str, eft: &str) -> [(String, Vec<u8>); 2] {
        [
            (
                format!("{runtime}/SPT.Server.deps.json"),
                format!(r#"{{"libraries":{{"SPT.Server/{version}-RELEASE+test":{{}}}}}}"#)
                    .into_bytes(),
            ),
            (
                format!("{runtime}/SPT_Data/configs/core.json"),
                format!(r#"{{"compatibleTarkovVersion":"{eft}"}}"#).into_bytes(),
            ),
        ]
    }

    fn fixture(
        legacy: bool,
        version: &str,
    ) -> (
        tempfile::TempDir,
        QumaDirs,
        Database,
        SptRelease,
        DownloadedRelease,
    ) {
        let root = tempfile::tempdir().unwrap();
        let dirs = if legacy {
            QumaDirs::from_legacy(root.path().join("spt-server"))
        } else {
            QumaDirs::from_root(root.path().to_path_buf())
        };
        std::fs::create_dir_all(&dirs.spt_server).unwrap();
        let old_layout = if legacy { "SPT" } else { "SPT_Runtime" };
        let current = format!(r#"{{"libraries":{{"SPT.Server/{version}-RELEASE+old":{{}}}}}}"#);
        std::fs::create_dir_all(dirs.spt_server.join(old_layout).join("SPT_Data/configs")).unwrap();
        std::fs::write(
            dirs.spt_server
                .join(old_layout)
                .join("SPT.Server.deps.json"),
            current,
        )
        .unwrap();
        std::fs::write(
            dirs.spt_server
                .join(old_layout)
                .join("SPT_Data/configs/core.json"),
            r#"{"compatibleTarkovVersion":"0.16.9-40087"}"#,
        )
        .unwrap();
        let db = Database::open(&dirs.db_path()).unwrap();
        let release = SptRelease {
            version: "4.1.7".into(),
            eft_version: "40087".into(),
            download_url: None,
        };
        let entries = markers(
            if legacy { "SPT" } else { "SPT_Runtime" },
            "4.1.7",
            "0.16.9-40087",
        );
        let archive_entries: Vec<(&str, &[u8])> = entries
            .iter()
            .map(|(p, b)| (p.as_str(), b.as_slice()))
            .collect();
        let archive = crate::spt::mods::tests::create_test_7z(&archive_entries);
        let downloaded = DownloadedRelease::from_test_archive(archive.path());
        (root, dirs, db, release, downloaded)
    }

    fn prepared(dirs: &QumaDirs) -> crate::server_transition::PreparedUpdate {
        crate::server_transition::test_prepared(dirs)
    }

    async fn outer_update_case(
        release_eft: &str,
        archive_eft: &str,
    ) -> (
        tempfile::TempDir,
        Result<()>,
        QumaDirs,
        Database,
        wiremock::MockServer,
        std::sync::Arc<std::sync::atomic::AtomicUsize>,
        std::sync::Arc<std::sync::atomic::AtomicUsize>,
    ) {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use wiremock::{
            matchers::{method, path_regex},
            Mock, MockServer, ResponseTemplate,
        };

        let (root, dirs, db, mut release, _downloaded) = fixture(true, "4.1.6");
        release.eft_version = release_eft.into();
        let archive_entries = markers("SPT", "4.1.7", archive_eft);
        let entries: Vec<(&str, &[u8])> = archive_entries
            .iter()
            .map(|(path, bytes)| (path.as_str(), bytes.as_slice()))
            .collect();
        let archive = crate::spt::mods::tests::create_test_7z(&entries);
        let downloaded = DownloadedRelease::from_test_archive(archive.path());
        let (server_path, binds) = {
            let volume = crate::cli::setup::create_container_opts(&dirs, "spt-test")
                .volumes
                .into_iter()
                .find(|volume| volume.container_path == "/opt/server")
                .unwrap();
            (
                volume.host_path.to_string_lossy().into_owned(),
                volume.to_bind_string(),
            )
        };
        let http = MockServer::start().await;
        let inspections = std::sync::Arc::new(AtomicUsize::new(0));
        let inspections_response = inspections.clone();
        let full_id = "a".repeat(64);
        Mock::given(method("GET"))
            .and(path_regex(r"/containers/spt-test/json$"))
            .respond_with(move |_: &wiremock::Request| {
                let running = inspections_response.fetch_add(1, Ordering::SeqCst) == 0;
                ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "Id": full_id,
                    "Config": {"Labels": {"managed-by": "quma"}},
                    "HostConfig": {"Binds": [binds]},
                    "Mounts": [{"Type": "bind", "Source": server_path, "Destination": "/opt/server", "RW": true}],
                    "State": {"Status": if running {"running"} else {"exited"}, "Running": running, "StartedAt": "2026-12-13T12:00:00Z"}
                }))
            })
            .mount(&http)
            .await;
        let stops = std::sync::Arc::new(AtomicUsize::new(0));
        let stops_response = stops.clone();
        Mock::given(method("POST"))
            .and(path_regex(r"/containers/spt-test/stop$"))
            .respond_with(move |_: &wiremock::Request| {
                stops_response.fetch_add(1, Ordering::SeqCst);
                ResponseTemplate::new(204)
            })
            .mount(&http)
            .await;
        let starts = std::sync::Arc::new(AtomicUsize::new(0));
        let starts_response = starts.clone();
        Mock::given(method("POST"))
            .and(path_regex(r"/containers/spt-test/start$"))
            .respond_with(move |_: &wiremock::Request| {
                starts_response.fetch_add(1, Ordering::SeqCst);
                ResponseTemplate::new(204)
            })
            .mount(&http)
            .await;

        let installed = crate::spt::detect::read_spt_version(&dirs.spt_server).unwrap();
        let layout = crate::spt::layout::detect_layout(&dirs.spt_server).unwrap();
        let mut config = crate::config::Config::default();
        config.server_container = Some("spt-test".into());
        let ctx = crate::cli::common::CliContext {
            dirs: dirs.clone(),
            spt_info: installed.clone(),
            config,
            db: Database::open(&dirs.db_path()).unwrap(),
            forge: crate::forge::client::ForgeClient::new().unwrap(),
            container_mgr: Some(crate::container::tests::manager(&http.uri())),
        };
        let result = crate::cli::spt::apply_downloaded_update(
            &ctx,
            &installed,
            layout,
            &release,
            &downloaded,
        )
        .await;
        drop(ctx);
        (root, result, dirs, db, http, stops, starts)
    }

    fn scoped_bytes(root: &Path, relative: &str) -> Vec<u8> {
        let scope = crate::spt::scoped::ScopedDir::open(root).unwrap();
        let mut file = scope.read_file_no_alias(Path::new(relative)).unwrap();
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes).unwrap();
        bytes
    }

    #[tokio::test]
    async fn selected_archive_eft_mismatch_refuses_before_lifecycle_backup_or_publication() {
        use std::sync::atomic::Ordering;

        let (root, result, dirs, db, _http, stops, starts) =
            outer_update_case("40088", "40087").await;
        assert!(result.is_err());
        assert_eq!(
            stops.load(Ordering::SeqCst),
            0,
            "invalid selected archive must not stop server"
        );
        assert_eq!(starts.load(Ordering::SeqCst), 0);
        assert!(
            !dirs.backup_dir("backups").exists(),
            "invalid selected archive must not create a backup"
        );
        assert_eq!(
            std::fs::read(dirs.spt_server.join("SPT/SPT.Server.deps.json")).unwrap(),
            br#"{"libraries":{"SPT.Server/4.1.6-RELEASE+old":{}}}"#
        );
        assert_eq!(
            std::fs::read(dirs.spt_server.join("SPT/SPT_Data/configs/core.json")).unwrap(),
            br#"{"compatibleTarkovVersion":"0.16.9-40087"}"#
        );
        assert!(db.headless_publication().unwrap().active.is_none());
        let _keep_fixture_alive = root;
    }

    #[tokio::test]
    async fn selected_archive_matching_spt_and_eft_updates_via_shipping_adapter() {
        use std::sync::atomic::Ordering;

        let (root, result, dirs, db, _http, stops, starts) =
            outer_update_case("40087", "40087").await;
        result.unwrap();
        assert_eq!(stops.load(Ordering::SeqCst), 1);
        assert_eq!(starts.load(Ordering::SeqCst), 1);
        assert!(dirs.backup_dir("backups").exists());
        assert_eq!(
            crate::spt::detect::read_spt_version(&dirs.spt_server)
                .unwrap()
                .spt_version,
            "4.1.7"
        );
        assert!(db.headless_publication().unwrap().active.is_none());
        let _keep_fixture_alive = root;
    }

    #[test]
    fn wrong_managed_role_is_rejected_before_server_lifecycle() {
        let root = tempfile::tempdir().unwrap();
        let dirs = QumaDirs::from_root(root.path().to_path_buf());
        let info: bollard::models::ContainerInspectResponse =
            serde_json::from_value(serde_json::json!({
                "id": "a".repeat(64),
                "config": { "labels": { "managed-by": "other" } }
            }))
            .unwrap();
        assert!(verify_managed_server(&info, &dirs).is_err());
    }

    #[test]
    fn unknown_inspection_state_is_not_interpreted_as_stopped() {
        assert!(classify_managed_state(None, None).is_err());
        assert!(classify_managed_state(Some("running"), None).is_err());
        assert!(classify_managed_state(Some("paused"), Some(false)).is_err());
        assert!(!classify_managed_state(Some("exited"), Some(false)).unwrap());
        assert!(classify_managed_state(Some("running"), Some(true)).unwrap());
    }

    #[test]
    fn synthetic_release_is_published_through_production_adapter() {
        for legacy in [false, true] {
            let (_root, dirs, db, release, downloaded) = fixture(legacy, "4.1.6");
            let runtime = if legacy { "SPT" } else { "SPT_Runtime" };
            let untouched = dirs.spt_server.join(runtime).join("untouched/blocked.dat");
            std::fs::create_dir_all(untouched.parent().unwrap()).unwrap();
            std::fs::write(&untouched, b"unrelated").unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&untouched, std::fs::Permissions::from_mode(0o000))
                    .unwrap();
            }
            let prepared = prepared(&dirs);
            tokio::runtime::Runtime::new()
                .unwrap()
                .block_on(apply_release_under_prepared(
                    &dirs,
                    &db,
                    &release,
                    &downloaded,
                    &prepared,
                ))
                .unwrap();
            let actual = crate::spt::scoped::ScopedDir::open(&dirs.spt_server).unwrap();
            verify_release_markers(
                &actual,
                if legacy {
                    crate::spt::layout::RuntimeLayout::Legacy
                } else {
                    crate::spt::layout::RuntimeLayout::Current
                },
                &release,
            )
            .unwrap();
            assert!(db.headless_publication().unwrap().active.is_none());
            assert_eq!(
                db.headless_publication().unwrap().fence,
                Some(BootFence::Stopped)
            );
            assert_eq!(std::fs::symlink_metadata(&untouched).unwrap().len(), 9);
            assert_eq!(
                scoped_bytes(&dirs.spt_server, &format!("{runtime}/SPT.Server.deps.json")),
                markers(
                    if legacy { "SPT" } else { "SPT_Runtime" },
                    "4.1.7",
                    "0.16.9-40087"
                )[0]
                .1
            );
        }
    }

    #[test]
    fn wrong_release_identity_and_owned_conflict_refuse_before_intent_or_effects() {
        let (_root, dirs, db, mut release, downloaded) = fixture(false, "4.1.6");
        let prepared = prepared(&dirs);
        release.version = "4.1.8".into();
        let before =
            std::fs::read(dirs.spt_server.join("SPT_Runtime/SPT.Server.deps.json")).unwrap();
        assert!(tokio::runtime::Runtime::new()
            .unwrap()
            .block_on(apply_release_under_prepared(
                &dirs,
                &db,
                &release,
                &downloaded,
                &prepared,
            ))
            .is_err());
        assert_eq!(
            std::fs::read(dirs.spt_server.join("SPT_Runtime/SPT.Server.deps.json")).unwrap(),
            before
        );
        assert!(db.headless_publication().unwrap().active.is_none());

        release.version = "4.1.7".into();
        release.eft_version = "40088".into();
        assert!(tokio::runtime::Runtime::new()
            .unwrap()
            .block_on(apply_release_under_prepared(
                &dirs,
                &db,
                &release,
                &downloaded,
                &prepared,
            ))
            .is_err());
        assert_eq!(
            std::fs::read(dirs.spt_server.join("SPT_Runtime/SPT.Server.deps.json")).unwrap(),
            before
        );
        assert!(db.headless_publication().unwrap().active.is_none());

        release.eft_version = "40087".into();
        let owner = db
            .insert_mod(None, None, "Claim", None, "1", "local", None, None)
            .unwrap();
        db.insert_file(owner, "SPT_Runtime/SPT.Server.deps.json", None, Some(1))
            .unwrap();
        assert!(tokio::runtime::Runtime::new()
            .unwrap()
            .block_on(apply_release_under_prepared(
                &dirs,
                &db,
                &release,
                &downloaded,
                &prepared,
            ))
            .is_err());
        assert_eq!(
            std::fs::read(dirs.spt_server.join("SPT_Runtime/SPT.Server.deps.json")).unwrap(),
            before
        );
        assert!(db.headless_publication().unwrap().active.is_none());
    }

    #[test]
    fn partial_application_failure_reopens_with_exact_dirty_intent() {
        let (_root, dirs, db, release, downloaded) = fixture(false, "4.1.6");
        let staged = stage_release(&dirs, &release, &downloaded).unwrap();
        let db_path = dirs.db_path();
        let prepared = prepared(&dirs);
        let transition = prepared.retained_transition();
        let result =
            tokio::runtime::Runtime::new()
                .unwrap()
                .block_on(apply_release_with_failure_hook(
                    &dirs,
                    &db,
                    &release,
                    staged,
                    &prepared,
                    |count| {
                        if count == 1 {
                            anyhow::bail!("injected failure after first file")
                        }
                        Ok(())
                    },
                ));
        assert!(result.is_err());
        let active = db.headless_publication().unwrap().active.unwrap();
        let intent_before = db.publication_intent(&active).unwrap().unwrap();
        assert!(intent_before.before_facts.contains("SPT.Server.deps.json"));
        assert!(intent_before
            .affected_facts
            .contains("SPT.Server.deps.json"));
        drop(prepared);
        drop(transition);
        drop(db);
        let reopened = Database::open(&db_path).unwrap();
        assert_eq!(
            reopened.headless_publication().unwrap().active.as_deref(),
            Some(active.as_str())
        );
        let intent_after = reopened.publication_intent(&active).unwrap().unwrap();
        assert_eq!(intent_after.before_facts, intent_before.before_facts);
        assert_eq!(intent_after.affected_facts, intent_before.affected_facts);
        assert_eq!(intent_after.metadata_before, intent_before.metadata_before);
        assert_eq!(intent_after.metadata_after, intent_before.metadata_after);
        assert_eq!(
            intent_after.boot_requirement,
            intent_before.boot_requirement
        );
    }
}

#[cfg(test)]
mod staging_tests {
    use super::*;
    use crate::spt::detect::read_spt_version;

    fn archive() -> tempfile::NamedTempFile {
        crate::spt::mods::tests::create_test_7z(&[
            (
                "SPT_Runtime/SPT.Server.deps.json",
                br#"{"libraries":{"SPT.Server/4.1.0-RELEASE":{}}}"#,
            ),
            (
                "SPT_Runtime/SPT_Data/configs/core.json",
                br#"{"compatibleTarkovVersion":"0.16.9.40087"}"#,
            ),
        ])
    }

    #[test]
    fn selected_release_is_fully_staged_and_version_checked() {
        let root = tempfile::tempdir().unwrap();
        let dirs = crate::dirs::QumaDirs::from_root(root.path().into());
        std::fs::create_dir_all(dirs.spt_server.join("SPT_Runtime/SPT_Data/configs")).unwrap();
        std::fs::write(
            dirs.spt_server.join("SPT_Runtime/SPT.Server.deps.json"),
            br#"{"libraries":{"SPT.Server/4.0.0-RELEASE":{}}}"#,
        )
        .unwrap();
        std::fs::write(
            dirs.spt_server
                .join("SPT_Runtime/SPT_Data/configs/core.json"),
            br#"{"compatibleTarkovVersion":"0.16.9.40087"}"#,
        )
        .unwrap();
        let archive = archive();
        let downloaded = DownloadedRelease::from_test_archive(archive.path());
        let release = SptRelease {
            version: "4.1.0".into(),
            eft_version: "40087".into(),
            download_url: Some("https://example.invalid/release.7z".into()),
        };

        let staged = stage_release(&dirs, &release, &downloaded).unwrap();

        let info = read_spt_version(staged.owner.path()).unwrap();
        assert_eq!(info.spt_version, "4.1.0");
        assert_eq!(info.tarkov_version, "0.16.9.40087");
        assert_eq!(staged.layout.directory(), "SPT_Runtime");
        assert_eq!(
            read_spt_version(&dirs.spt_server).unwrap().spt_version,
            "4.0.0"
        );
    }

    #[test]
    fn mismatched_release_version_fails_during_preflight() {
        let root = tempfile::tempdir().unwrap();
        let dirs = crate::dirs::QumaDirs::from_root(root.path().into());
        std::fs::create_dir_all(dirs.spt_server.join("SPT_Runtime/SPT_Data/configs")).unwrap();
        std::fs::write(
            dirs.spt_server.join("SPT_Runtime/SPT.Server.deps.json"),
            br#"{"libraries":{"SPT.Server/4.0.0-RELEASE":{}}}"#,
        )
        .unwrap();
        std::fs::write(
            dirs.spt_server
                .join("SPT_Runtime/SPT_Data/configs/core.json"),
            br#"{"compatibleTarkovVersion":"0.16.9.40087"}"#,
        )
        .unwrap();
        let archive = archive();
        let downloaded = DownloadedRelease::from_test_archive(archive.path());
        let release = SptRelease {
            version: "4.0.0".into(),
            eft_version: "40087".into(),
            download_url: Some("https://example.invalid/release.7z".into()),
        };

        assert!(stage_release(&dirs, &release, &downloaded).is_err());
    }
}
