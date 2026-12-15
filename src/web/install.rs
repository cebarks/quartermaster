use std::sync::Arc;

use parking_lot::Mutex;

use crate::db::Database;
use crate::dirs::QumaDirs;
use crate::forge::client::ForgeClient;
use crate::forge::models::ForgeVersion;

#[derive(Clone)]
pub(crate) struct ApprovedRequestInstall {
    pub request_id: i64,
    pub requester_id: i64,
    pub forge_mod_id: i64,
    pub mod_name: String,
    pub mod_slug: Option<String>,
    pub version_id: i64,
    pub version: String,
}

#[allow(clippy::too_many_arguments)] // Keep the existing operation boundary and its explicit authority inputs.
pub(crate) async fn install_forge_mod_batch(
    forge: &ForgeClient,
    db: &Arc<Mutex<Database>>,
    dirs: &QumaDirs,
    config: &crate::config::Config,
    container_mgr: Option<&crate::container::ContainerManager>,
    forge_mod_id: i64,
    mod_name: &str,
    mod_slug: Option<&str>,
    version: &ForgeVersion,
    request: Option<ApprovedRequestInstall>,
) -> anyhow::Result<i64> {
    let db_snapshot = Arc::clone(db);
    anyhow::ensure!(
        actix_web::web::block(move || {
            let db = db_snapshot.lock();
            Ok::<_, anyhow::Error>(db.get_mod_by_forge_id(forge_mod_id)?.is_none())
        })
        .await??,
        "mod is already installed"
    );

    let plan = crate::ops::prefetch_web_update_dependencies(forge, db, dirs, forge_mod_id, version)
        .await?;
    let link = version
        .link
        .as_deref()
        .ok_or_else(|| anyhow::anyhow!("version has no download link"))?;
    let owner = tempfile::tempdir()?;
    let archive_path = owner.path().join("parent.zip");
    forge.download_file(link, &archive_path).await?;

    let transition = crate::server_transition::acquire(dirs).await?;
    let prepared =
        crate::server_transition::prepare_update(transition, config, dirs, container_mgr, None)
            .await?;
    prepared.validate(dirs)?;
    anyhow::ensure!(
        crate::spt::detect::read_spt_version(&dirs.spt_server)?.spt_version == plan.spt_version
            && crate::spt::layout::detect_layout(&dirs.spt_server)? == plan.layout,
        "SPT version or runtime layout changed during install download"
    );
    let check_db = Arc::clone(db);
    let plan = actix_web::web::block(move || {
        let db = check_db.lock();
        crate::ops::validate_web_update_dependency_state(&db, &plan)?;
        anyhow::ensure!(
            db.get_mod_by_forge_id(forge_mod_id)?.is_none(),
            "mod became installed while download was in progress"
        );
        Ok::<_, anyhow::Error>(plan)
    })
    .await??;

    if let Some(claim) = &request {
        anyhow::ensure!(
            claim.forge_mod_id == forge_mod_id
                && claim.version_id == version.id
                && claim.version == version.version
                && claim.mod_name == mod_name
                && claim.mod_slug.as_deref() == mod_slug,
            "selected request install identity changed"
        );
        let claim = claim.clone();
        let check_db = Arc::clone(db);
        actix_web::web::block(move || {
            let db = check_db.lock();
            let current = db
                .get_mod_request(claim.request_id)?
                .ok_or_else(|| anyhow::anyhow!("approved request no longer exists"))?;
            anyhow::ensure!(
                current.id == claim.request_id
                    && current.user_id == claim.requester_id
                    && current.forge_mod_id == claim.forge_mod_id
                    && current.mod_name == claim.mod_name
                    && current.mod_slug == claim.mod_slug
                    && current.status == "approved",
                "request is no longer the same approved install"
            );
            Ok::<_, anyhow::Error>(())
        })
        .await??;
    }

    let (_dep_ids, dep_nodes) = crate::ops::apply_prefetched_web_update_dependencies(
        prepared.clone(),
        plan,
        db,
        dirs,
        config,
    )
    .await?;
    let params = crate::cli::install::ModInstallParams {
        forge_mod_id,
        forge_version_id: version.id,
        download_url: link,
        name: mod_name,
        slug: mod_slug,
        version: &version.version,
        guid: None,
    };
    crate::cli::install::install_owned_archive_then(
        prepared, owner, archive_path, db, dirs, config, &params, move |db, db_id| {
        let tx = db.begin_transaction()?;
        record_dependency_edges(db, db_id, &dep_nodes)?;
        if let Some(claim) = request {
            let current = db.get_mod_request(claim.request_id)?.ok_or_else(|| anyhow::anyhow!("request disappeared before install completion"))?;
            anyhow::ensure!(current.user_id == claim.requester_id && current.forge_mod_id == claim.forge_mod_id
                && current.mod_name == claim.mod_name && current.mod_slug == claim.mod_slug && current.status == "approved",
                "request changed before installation completion");
            anyhow::ensure!(tx.execute("UPDATE mod_requests SET status='installed' WHERE id=?1 AND status='approved'",[claim.request_id])? == 1, "approved request changed before installation could be recorded");
            tx.execute("INSERT INTO request_status_log (request_id, from_status, to_status, comment) VALUES (?1,'approved','installed','Installed from request')",[claim.request_id])?;

            tx.commit()?;
        } else {
            tx.commit()?;
            crate::ops::complete_matching_requests(db,forge_mod_id)?;
        }
        Ok(())
    }).await
}

fn record_dependency_edges(
    db: &Database,
    parent_id: i64,
    nodes: &[crate::forge::models::DependencyNode],
) -> anyhow::Result<()> {
    for node in nodes {
        if node.conflict {
            continue;
        }
        let dependency = db.get_mod_by_forge_id(node.id)?;
        db.insert_dependency(
            parent_id,
            dependency.as_ref().map(|mod_info| mod_info.id),
            Some(node.id),
            Some(&node.name),
            None,
        )?;
        if let Some(dependency) = dependency {
            record_dependency_edges(db, dependency.id, &node.dependencies)?;
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub async fn web_download_extract_and_record(
    forge: &ForgeClient,
    db: &Arc<Mutex<Database>>,
    dirs: &QumaDirs,
    config: &crate::config::Config,
    container_mgr: Option<&crate::container::ContainerManager>,
    mod_id: i64,
    mod_name: &str,
    mod_slug: Option<&str>,
    version: &ForgeVersion,
) -> anyhow::Result<i64> {
    let link = version
        .link
        .as_deref()
        .ok_or_else(|| anyhow::anyhow!("version has no download link"))?;
    let tmp_dir = tempfile::tempdir()?;
    let archive_path = tmp_dir.path().join("mod.zip");
    forge.download_file(link, &archive_path).await?;

    let version_id = version.id;
    let version_str = version.version.clone();
    let mod_name_owned = mod_name.to_string();
    let mod_slug_owned = mod_slug.map(|s| s.to_string());
    let db = Arc::clone(db);
    let dirs = dirs.clone();
    let config = config.clone();
    let transition = crate::server_transition::acquire(&dirs).await?;
    let prepared =
        crate::server_transition::prepare_update(transition, &config, &dirs, container_mgr, None)
            .await?;
    let db_id = actix_web::web::block(move || {
        let _archive_owner = tmp_dir;
        let db = {
            let original = db.lock();
            original.open_worker_from(&dirs.db_path())?
        };
        crate::ops::install_mod_from_archive_prepared(
            &prepared,
            &crate::ops::InstallRequest {
                db: &db,
                dirs: &dirs,
                config: &config,
                forge_mod_id: Some(mod_id),
                version_id: Some(version_id),
                name: &mod_name_owned,
                slug: mod_slug_owned.as_deref(),
                version: &version_str,
                archive_path: &archive_path,
                source: crate::ops::ModSource::Forge,
                source_url: None,
                guid: None,
            },
        )
    })
    .await??;

    Ok(db_id)
}

pub async fn web_install_from_url(
    forge: &ForgeClient,
    db: &Arc<Mutex<Database>>,
    dirs: &QumaDirs,
    config: &crate::config::Config,
    container_mgr: Option<&crate::container::ContainerManager>,
    url: &str,
    mod_name: &str,
) -> anyhow::Result<i64> {
    let tmp_dir = tempfile::tempdir()?;
    let archive_path = tmp_dir.path().join("mod.zip");
    forge.download_file(url, &archive_path).await?;

    let mod_name_owned = mod_name.to_string();
    let url_owned = url.to_string();
    let db = Arc::clone(db);
    let dirs = dirs.clone();
    let config = config.clone();
    let transition = crate::server_transition::acquire(&dirs).await?;
    let prepared =
        crate::server_transition::prepare_update(transition, &config, &dirs, container_mgr, None)
            .await?;
    let db_id = actix_web::web::block(move || {
        let _archive_owner = tmp_dir;
        let db = {
            let original = db.lock();
            original.open_worker_from(&dirs.db_path())?
        };
        crate::ops::install_mod_from_archive_prepared(
            &prepared,
            &crate::ops::InstallRequest {
                db: &db,
                dirs: &dirs,
                config: &config,
                forge_mod_id: None,
                version_id: None,
                name: &mod_name_owned,
                slug: None,
                version: "unknown",
                archive_path: &archive_path,
                source: crate::ops::ModSource::Url,
                source_url: Some(&url_owned),
                guid: None,
            },
        )
    })
    .await??;

    Ok(db_id)
}
