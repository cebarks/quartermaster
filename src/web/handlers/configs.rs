use actix_session::Session;
use actix_web::web::{self, Data, Form, Html, Path, Query};
use actix_web::HttpRequest;
use actix_web::HttpResponse;
use askama::Template;

use crate::config_mgmt::ModConfigSet;
use crate::db::rbac::Permission;
use crate::web::auth::{require_auth, require_permission, SessionUser};
use crate::web::error::WebError;
use crate::web::flash::{set_flash, take_flash, FlashMessage, FlashType};
use crate::web::nav::NavContext;
use crate::web::state::AppState;

#[allow(unused_imports)]
mod filters {
    pub use crate::web::template_filters::*;
}

// -- Templates --

#[derive(Template)]
#[template(path = "configs/list.html")]
struct ConfigListTemplate {
    user: SessionUser,
    nav: NavContext,
    flash: Option<FlashMessage>,
    csrf_token: String,
    config_sets: Vec<ModConfigSet>,
}

#[derive(Template)]
#[template(path = "configs/editor.html")]
struct ConfigEditorTemplate {
    user: SessionUser,
    nav: NavContext,
    flash: Option<FlashMessage>,
    csrf_token: String,
    mod_id: i64,
    mod_name: String,
    filename: String,
    content: String,
    can_edit: bool,
    server_stopped: bool,
}

#[derive(Template)]
#[template(path = "configs/history.html")]
struct ConfigHistoryTemplate {
    user: SessionUser,
    nav: NavContext,
    flash: Option<FlashMessage>,
    csrf_token: String,
    mod_id: i64,
    mod_name: String,
    filename: String,
    entries: Vec<crate::config_mgmt::HistoryEntry>,
    can_restore: bool,
    server_stopped: bool,
}

#[derive(Template)]
#[template(path = "configs/history_view.html")]
struct ConfigHistoryViewTemplate {
    user: SessionUser,
    nav: NavContext,
    flash: Option<FlashMessage>,
    csrf_token: String,
    mod_id: i64,
    mod_name: String,
    filename: String,
    rev: String,
    content: String,
    can_restore: bool,
    server_stopped: bool,
}

// -- Path extractors --

#[derive(serde::Deserialize)]
pub struct ConfigFilePath {
    pub id: i64,
    pub file: String,
}

#[derive(serde::Deserialize)]
pub struct RestoreForm {
    pub csrf_token: String,
    pub rev: String,
}

#[derive(serde::Deserialize)]
pub struct SaveForm {
    pub csrf_token: String,
    pub content: String,
}

#[derive(serde::Deserialize)]
pub struct HistoryViewQuery {
    pub rev: String,
}

// -- Helpers --

const UNMANAGED_CONFIG_GUIDANCE: &str = "Config edits require a layered install with its runtime unmounted and the local server endpoint refusing connections. Stop the server, unmount the runtime, and retry; remote, responsive, or uncertain endpoints are not accepted as stopped proof.";

fn unmanaged_loopback_endpoint(host: &str, port: u16) -> Option<std::net::SocketAddr> {
    let address = host.parse::<std::net::IpAddr>().ok()?;
    (address.is_loopback() && port != 0).then_some(std::net::SocketAddr::new(address, port))
}

fn unmanaged_server_endpoint(
    config: &crate::config::Config,
    dirs: &crate::dirs::QumaDirs,
) -> Option<std::net::SocketAddr> {
    // Only fall back to a complete HTTP config, never to guessed address fields.
    let http = if config.server_host.is_none() || config.server_port.is_none() {
        crate::spt::detect::read_http_config(&dirs.spt_server)
    } else {
        None
    };
    let host = config
        .server_host
        .as_deref()
        .or_else(|| http.as_ref().map(|(host, _)| host.as_str()))?;
    let port = config
        .server_port
        .or_else(|| http.as_ref().map(|(_, port)| *port))?;
    unmanaged_loopback_endpoint(host, port)
}

fn unmanaged_runtime_unmounted(dirs: &crate::dirs::QumaDirs) -> bool {
    let overlay = dirs.spt_overlay();
    #[cfg(test)]
    if let Some(mountinfo) = b1_review_strict_tests::mountinfo_for(&overlay.merged_dir) {
        return mountinfo.is_ok_and(|bytes| overlay.require_unmounted_in(&bytes).is_ok());
    }
    overlay.require_unmounted().is_ok()
}

fn unmanaged_config_probe_allows_edit(
    legacy: bool,
    mounted: Result<bool, ()>,
    endpoint: Option<std::net::SocketAddr>,
    probe: std::io::Result<()>,
) -> bool {
    !legacy
        && matches!(mounted, Ok(false))
        && endpoint.is_some()
        && matches!(probe, Err(error) if error.kind() == std::io::ErrorKind::ConnectionRefused)
}

async fn unmanaged_config_edit_allowed(
    config: &crate::config::Config,
    dirs: &crate::dirs::QumaDirs,
) -> bool {
    if dirs.is_legacy() || !unmanaged_runtime_unmounted(dirs) {
        return false;
    }
    let Some(endpoint) = unmanaged_server_endpoint(config, dirs) else {
        return false;
    };
    #[cfg(test)]
    if let Some(probe) = b1_review_strict_tests::probe_for(dirs, endpoint) {
        return unmanaged_config_probe_allows_edit(false, Ok(false), Some(endpoint), probe);
    }
    let probe = match tokio::time::timeout(
        std::time::Duration::from_secs(2),
        tokio::net::TcpStream::connect(endpoint),
    )
    .await
    {
        Ok(Ok(_stream)) => Ok(()),
        Ok(Err(error)) => Err(error),
        Err(_) => Err(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            "loopback connection timed out",
        )),
    };
    unmanaged_config_probe_allows_edit(false, Ok(false), Some(endpoint), probe)
}

async fn config_server_stopped(state: &AppState) -> bool {
    let config = state.config_cloned();
    if config.server_container.is_none() {
        let Ok(guard) = crate::server_transition::acquire(&state.dirs).await else {
            return false;
        };
        return unmanaged_config_edit_allowed(&config, &state.dirs).await
            && guard.validate(&state.dirs).is_ok();
    }
    crate::server_transition::server_running_for_update(
        &config,
        &state.dirs,
        state.container_mgr.as_deref(),
    )
    .await
    .map(|running| !running)
    .unwrap_or(false)
}

async fn prepare_config_update(
    state: &AppState,
    transition: std::sync::Arc<crate::server_transition::TransitionGuard>,
    config: &crate::config::Config,
    dirs: &crate::dirs::QumaDirs,
) -> Result<crate::server_transition::PreparedUpdate, WebError> {
    if config.server_container.is_none() {
        if !unmanaged_config_edit_allowed(config, dirs).await {
            return Err(WebError::Conflict(UNMANAGED_CONFIG_GUIDANCE.to_string()));
        }
        #[cfg(test)]
        b1_review_strict_tests::record_preparation(dirs);
        let prepared = crate::server_transition::prepare_unmanaged_config_update(transition, dirs)
            .await
            .map_err(|_| WebError::Conflict(UNMANAGED_CONFIG_GUIDANCE.to_string()))?;
        if !unmanaged_config_edit_allowed(config, dirs).await {
            return Err(WebError::Conflict(UNMANAGED_CONFIG_GUIDANCE.to_string()));
        }
        return Ok(prepared);
    }
    crate::server_transition::prepare_update(
        transition,
        config,
        dirs,
        state.container_mgr.as_deref(),
        None,
    )
    .await
    .map_err(config_preparation_error)
}

fn config_preparation_error(error: anyhow::Error) -> WebError {
    if error.is::<crate::server_transition::ServerRunning>() {
        WebError::Conflict(
            "Stop the server before saving or restoring configuration, then retry.".to_string(),
        )
    } else {
        WebError::from(error)
    }
}

#[cfg(test)]
mod unmanaged_config_policy_tests {
    use super::*;

    fn refused() -> std::io::Result<()> {
        Err(std::io::ErrorKind::ConnectionRefused.into())
    }

    #[test]
    fn only_literal_loopback_addresses_are_probeable() {
        assert_eq!(
            unmanaged_loopback_endpoint("127.0.0.1", 6969),
            Some("127.0.0.1:6969".parse().unwrap())
        );
        assert_eq!(
            unmanaged_loopback_endpoint("::1", 6969),
            Some("[::1]:6969".parse().unwrap())
        );
        assert_eq!(unmanaged_loopback_endpoint("192.0.2.1", 6969), None);
        assert_eq!(unmanaged_loopback_endpoint("server.example", 6969), None);
    }

    #[test]
    fn only_refused_loopback_on_unmounted_layered_install_is_accepted() {
        let endpoint = unmanaged_loopback_endpoint("127.0.0.1", 6969);
        assert!(unmanaged_config_probe_allows_edit(
            false,
            Ok(false),
            endpoint,
            refused()
        ));
        assert!(!unmanaged_config_probe_allows_edit(
            true,
            Ok(false),
            endpoint,
            refused()
        ));
        assert!(!unmanaged_config_probe_allows_edit(
            false,
            Ok(true),
            endpoint,
            refused()
        ));
        assert!(!unmanaged_config_probe_allows_edit(
            false,
            Err(()),
            endpoint,
            refused()
        ));
        assert!(!unmanaged_config_probe_allows_edit(
            false,
            Ok(false),
            None,
            refused()
        ));
        assert!(!unmanaged_config_probe_allows_edit(
            false,
            Ok(false),
            endpoint,
            Ok(())
        ));
        for kind in [
            std::io::ErrorKind::TimedOut,
            std::io::ErrorKind::ConnectionReset,
            std::io::ErrorKind::PermissionDenied,
            std::io::ErrorKind::AddrNotAvailable,
        ] {
            assert!(!unmanaged_config_probe_allows_edit(
                false,
                Ok(false),
                endpoint,
                Err(kind.into())
            ));
        }
    }
}

#[cfg(test)]
mod b1_review_strict_tests;

/// Validate config filename to prevent path traversal.
fn validate_filename(name: &str) -> Result<(), WebError> {
    if name.contains('/') || name.contains('\\') || name.contains("..") || name.is_empty() {
        return Err(WebError::BadRequest("Invalid config filename".to_string()));
    }
    Ok(())
}

/// Find the mod directory name on disk for a given mod ID.
fn find_mod_dir_for_id(state: &AppState, mod_id: i64) -> Result<(String, String), WebError> {
    let db = state.db.lock();
    let mod_info = db
        .get_mod(mod_id)
        .map_err(WebError::from)?
        .ok_or(WebError::NotFound)?;
    let mod_dir = state
        .config_mgmt
        .find_mod_dir(&mod_info.name)
        .map_err(WebError::from)?
        .ok_or(WebError::NotFound)?;
    Ok((mod_info.name, mod_dir))
}

enum ConfigMutation {
    Save(String),
    Restore(String),
}

struct ConfigMutationContext {
    app_db: std::sync::Arc<parking_lot::Mutex<crate::db::Database>>,
    dirs: crate::dirs::QumaDirs,
    config_mgmt: crate::config_mgmt::ConfigManager,
    prepared: crate::server_transition::PreparedUpdate,
    mod_id: i64,
    config_rel: std::path::PathBuf,
    author: String,
}

type InstalledFileClaim = (
    i64,
    Option<i64>,
    Option<i64>,
    Option<String>,
    Option<i64>,
    bool,
);

fn publish_config_mutation(
    context: ConfigMutationContext,
    mutation: ConfigMutation,
) -> Result<bool, WebError> {
    let ConfigMutationContext {
        app_db,
        dirs,
        config_mgmt,
        prepared,
        mod_id,
        config_rel,
        author,
    } = context;
    prepared.validate(&dirs).map_err(WebError::from)?;

    // Bind the blocking worker to the original application connection, and keep
    // the shared mutex only for this short identity handover.
    let (mod_info, db) = {
        let original = app_db.lock();
        let mod_info = original
            .get_mod(mod_id)
            .map_err(WebError::from)?
            .ok_or(WebError::NotFound)?;
        if mod_info.disabled {
            return Err(WebError::UnprocessableEntity(
                "Cannot edit configuration for a disabled mod".to_string(),
            ));
        }
        let worker = original
            .open_worker_from(&dirs.db_path())
            .map_err(WebError::from)?;
        (mod_info, worker)
    };
    let state = db.headless_publication().map_err(WebError::from)?;
    if db
        .certification_dirty_reason()
        .map_err(WebError::from)?
        .is_some()
    {
        return Err(WebError::UnprocessableEntity(
            "Source publication is already dirty; resolve it before editing config".to_string(),
        ));
    }
    let mod_name = mod_info.name.clone();
    let mod_dir = config_mgmt
        .find_mod_dir(&mod_name)
        .map_err(WebError::from)?
        .ok_or(WebError::NotFound)?;
    let target = config_mgmt
        .config_path(&mod_dir, &config_rel)
        .map_err(|error| {
            if error.to_string() == "config target has multiple links" {
                WebError::UnprocessableEntity(
                    "Config target conflicts with an aliased installed file".to_string(),
                )
            } else {
                WebError::from(error)
            }
        })?;
    let runtime = dirs.server_runtime_dir().map_err(WebError::from)?;
    let relative = runtime
        .strip_prefix(&dirs.spt_server)
        .map_err(|error| WebError::Internal(anyhow::anyhow!(error)))?
        .join("user/mods")
        .join(&mod_dir)
        .join("config")
        .join(&config_rel);
    let relative_text = relative
        .to_str()
        .ok_or_else(|| WebError::BadRequest("Config path is not valid UTF-8".to_string()))?;
    {
        let disabled_root = dirs.disabled_dir();
        match crate::spt::scoped::ScopedDir::open(&disabled_root) {
            Ok(disabled) => {
                disabled
                    .require_unaliased_directories(
                        relative.parent().ok_or_else(|| {
                            WebError::BadRequest("Invalid config path".to_string())
                        })?,
                    )
                    .map_err(WebError::from)?;
                match std::fs::symlink_metadata(disabled_root.join(&relative)) {
                    Ok(metadata) => {
                        if metadata.is_file() {
                            use std::os::unix::fs::MetadataExt;
                            if metadata.nlink() != 1 {
                                return Err(WebError::UnprocessableEntity(
                                    "Config target conflicts with aliased disabled state".into(),
                                ));
                            }
                        }
                        return Err(WebError::UnprocessableEntity(
                            "Config target conflicts with disabled mod state".to_string(),
                        ));
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                        if disabled
                            .blocks_lower_layer(&relative)
                            .map_err(WebError::from)?
                        {
                            return Err(WebError::UnprocessableEntity(
                                "Config target conflicts with disabled mod state".to_string(),
                            ));
                        }
                    }
                    Err(error) => return Err(WebError::from(error)),
                }
            }
            Err(error)
                if error
                    .downcast_ref::<std::io::Error>()
                    .is_some_and(|error| error.kind() == std::io::ErrorKind::NotFound) => {}
            Err(error) => return Err(WebError::from(error)),
        }
    }
    let (layer, layer_relative) = if dirs.is_legacy() {
        (
            crate::headless::publication::SourceLayer::ModOverlay,
            relative.clone(),
        )
    } else if let Ok(path) = target.strip_prefix(dirs.runtime_upper()) {
        (
            crate::headless::publication::SourceLayer::RuntimeUpper,
            path.to_path_buf(),
        )
    } else if let Ok(path) = target.strip_prefix(dirs.mod_overlay()) {
        (
            crate::headless::publication::SourceLayer::ModOverlay,
            path.to_path_buf(),
        )
    } else if let Ok(path) = target.strip_prefix(&dirs.spt_server) {
        (
            crate::headless::publication::SourceLayer::Installed,
            path.to_path_buf(),
        )
    } else {
        return Err(WebError::UnprocessableEntity(
            "Config target is outside the installation's effective layers".to_string(),
        ));
    };
    if layer_relative != relative {
        return Err(WebError::UnprocessableEntity(
            "Config target does not map to the expected SPT-relative path".to_string(),
        ));
    }
    let layer_relative_text = layer_relative
        .to_str()
        .ok_or_else(|| WebError::BadRequest("Config path is not valid UTF-8".to_string()))?;

    let current = config_mgmt
        .read_config(&mod_dir, &config_rel)
        .map_err(WebError::from)?;
    let (content, restore_rev) = match mutation {
        ConfigMutation::Save(content) => {
            crate::config_mgmt::ConfigManager::validate_config_content(&content)
                .map_err(|error| WebError::BadRequest(error.to_string()))?;
            (content, None)
        }
        ConfigMutation::Restore(rev) => {
            let content = config_mgmt
                .content_at_rev(&mod_dir, &config_rel, &rev)
                .map_err(WebError::from)?;
            crate::config_mgmt::ConfigManager::validate_config_content(&content)
                .map_err(|error| WebError::UnprocessableEntity(error.to_string()))?;
            (content, Some(rev))
        }
    };
    if current == content {
        return Ok(false);
    }

    // Refuse unsafe targets and bind both the prior bytes/absence and requested
    // bytes to the selected physical layer before the file or history is touched.
    let before = match std::fs::symlink_metadata(&target) {
        Ok(metadata) if metadata.is_file() && !metadata.file_type().is_symlink() => {
            crate::headless::publication::source_fact_from_file_at_layer(
                &dirs,
                layer.clone(),
                layer_relative_text,
            )
            .map_err(WebError::from)?
        }
        Ok(_) => {
            return Err(WebError::UnprocessableEntity(
                "Config target is not a regular file".to_string(),
            ));
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            crate::headless::publication::source_fact_absent(relative_text)
        }
        Err(error) => return Err(WebError::from(error)),
    };
    let affected = crate::headless::publication::source_fact_from_bytes_at_layer(
        relative_text,
        layer.clone(),
        content.as_bytes(),
    );
    let files = db.get_files_for_mod(mod_info.id).map_err(WebError::from)?;
    let metadata_owner = crate::ops::metadata_mod(&mod_info, &files);
    let mods = db.list_mods().map_err(WebError::from)?;
    let normalized_dir = |name: &str| name.to_lowercase().replace(['-', '_', ' '], "");
    if mods.iter().any(|owner| {
        owner.id != mod_info.id && normalized_dir(&owner.name) == normalized_dir(&mod_dir)
    }) {
        return Err(WebError::UnprocessableEntity(
            "Config directory is claimed by multiple installed mods".to_string(),
        ));
    }
    let matching_claims: Vec<InstalledFileClaim> = {
        let mut statement = db
            .conn()
            .prepare(
                "SELECT f.id, f.mod_id, f.addon_id, f.file_hash, f.file_size,
                        EXISTS(SELECT 1 FROM pending_file_rehashes p WHERE p.file_id = f.id)
                 FROM installed_files f WHERE f.file_path = ?1 ORDER BY f.id",
            )
            .map_err(WebError::from)?;
        let rows = statement
            .query_map([relative_text], |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get::<_, i64>(5)? != 0,
                ))
            })
            .map_err(WebError::from)?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(WebError::from)?
    };
    if matching_claims.len() > 1 {
        return Err(WebError::UnprocessableEntity(
            "Config target has conflicting installed-file ownership".to_string(),
        ));
    }
    let (tracked_file, metadata_after) =
        if let Some((file_id, owner_mod, owner_addon, old_hash, old_size, pending_rehash)) =
            matching_claims.first()
        {
            if *owner_mod != Some(mod_info.id) || owner_addon.is_some() {
                return Err(WebError::UnprocessableEntity(
                    "Config target has conflicting installed-file ownership".to_string(),
                ));
            }
            let (Some(old_hash), Some(old_size)) = (old_hash.as_ref(), *old_size) else {
                return Err(WebError::UnprocessableEntity(
                    "Tracked config has incomplete installed-file evidence".to_string(),
                ));
            };
            if *pending_rehash {
                return Err(WebError::UnprocessableEntity(
                    "Tracked config has a pending checksum rehash".to_string(),
                ));
            }
            let layer_root = match &layer {
                crate::headless::publication::SourceLayer::RuntimeUpper => dirs.runtime_upper(),
                crate::headless::publication::SourceLayer::ModOverlay => dirs.mod_overlay(),
                crate::headless::publication::SourceLayer::Installed => dirs.spt_server.clone(),
                crate::headless::publication::SourceLayer::Disabled => unreachable!(),
            };
            let mut file = crate::spt::scoped::ScopedDir::open(&layer_root)
                .and_then(|scope| scope.read_file_no_alias(&layer_relative))
                .map_err(WebError::from)?;
            let mut bytes = Vec::new();
            std::io::Read::read_to_end(&mut file, &mut bytes).map_err(WebError::from)?;
            if bytes.len() as i64 != old_size
                || crate::spt::mods::compute_hash_public(&bytes) != *old_hash
            {
                return Err(WebError::UnprocessableEntity(
                    "Tracked config checksum does not match installed-file evidence".to_string(),
                ));
            }
            let new_hash = crate::spt::mods::compute_hash_public(content.as_bytes());
            let mut after = metadata_owner.clone();
            let metadata_file = after
                .files
                .iter_mut()
                .find(|file| file.path == relative_text)
                .ok_or_else(|| {
                    WebError::UnprocessableEntity(
                        "Tracked config owner metadata is incomplete".to_string(),
                    )
                })?;
            if metadata_file.hash.as_deref() != Some(old_hash)
                || metadata_file.size != Some(old_size)
            {
                return Err(WebError::UnprocessableEntity(
                    "Tracked config metadata changed during preflight".to_string(),
                ));
            }
            metadata_file.hash = Some(new_hash.clone());
            metadata_file.size = Some(content.len() as i64);
            (
                Some((*file_id, old_hash.clone(), old_size, new_hash)),
                after,
            )
        } else {
            (None, metadata_owner.clone())
        };
    let fence = state
        .fence
        .unwrap_or(crate::headless::publication::BootFence::Stopped);
    let publication = crate::headless::publication::PublicationWrite::begin(
        &dirs,
        &db,
        prepared.transition_guard(),
        crate::headless::publication::WriteIntent::new(
            crate::headless::publication::next_write_id("config"),
            None,
            vec![affected],
            Some(fence),
        )
        .with_before(vec![before.clone()])
        .with_metadata(crate::headless::publication::MetadataEvidence::new(
            crate::headless::publication::MetadataState::Present(metadata_owner),
            crate::headless::publication::MetadataState::Present(metadata_after),
        )),
    )
    .map_err(WebError::from)?;

    crate::headless::publication::verify_source_facts(&dirs, std::slice::from_ref(&before))
        .map_err(WebError::from)?;
    prepared.validate(&dirs).map_err(WebError::from)?;
    match restore_rev {
        Some(rev) => config_mgmt
            .restore_config_content(&mod_dir, &config_rel, &content, &rev, &author)
            .map_err(WebError::from)?,
        None => {
            config_mgmt
                .save_config(&mod_dir, &config_rel, &content, &author)
                .map_err(WebError::from)?;
        }
    }
    if let Some((file_id, old_hash, old_size, new_hash)) = tracked_file {
        let changed = db
            .conn()
            .execute(
                "UPDATE installed_files SET file_hash = ?1, file_size = ?2
                 WHERE id = ?3 AND mod_id = ?4 AND addon_id IS NULL AND file_path = ?5
                   AND file_hash = ?6 AND file_size = ?7
                   AND NOT EXISTS (SELECT 1 FROM pending_file_rehashes p WHERE p.file_id = installed_files.id)",
                rusqlite::params![
                    new_hash,
                    content.len() as i64,
                    file_id,
                    mod_info.id,
                    relative_text,
                    old_hash,
                    old_size,
                ],
            )
            .map_err(WebError::from)?;
        if changed != 1 {
            return Err(WebError::UnprocessableEntity(
                "Tracked config ownership changed during publication".to_string(),
            ));
        }
    }
    publication
        .seal(&db, prepared.transition_guard())
        .map_err(WebError::from)?;
    Ok(true)
}

// -- Handlers --

/// GET /configs — list all mods with config files
pub async fn configs_list(
    state: Data<AppState>,
    req: HttpRequest,
    session: Session,
) -> actix_web::Result<Html> {
    let user = require_auth(&req)?;
    let flash = take_flash(&session);
    let csrf_token = crate::web::csrf::get_or_create_token(&session);
    let nav = NavContext::from_state(&state);
    let db = state.db.clone();
    let config_mgmt = state.config_mgmt.clone();

    let config_sets = web::block(move || {
        let db = db.lock();
        config_mgmt.discover_configs(&db)
    })
    .await
    .map_err(WebError::from)?
    .map_err(WebError::from)?;

    let tmpl = ConfigListTemplate {
        user,
        nav,
        flash,
        csrf_token,
        config_sets,
    };
    Ok(Html::new(tmpl.render().map_err(WebError::from)?))
}

/// GET /mods/{id}/config/{file} — config editor page
pub async fn config_editor(
    state: Data<AppState>,
    req: HttpRequest,
    session: Session,
    path: Path<ConfigFilePath>,
) -> actix_web::Result<Html> {
    let user = require_auth(&req)?;
    let flash = take_flash(&session);
    let csrf_token = crate::web::csrf::get_or_create_token(&session);
    let nav = NavContext::from_state(&state);
    let path = path.into_inner();

    validate_filename(&path.file)?;

    let (mod_name, mod_dir) = find_mod_dir_for_id(&state, path.id)?;
    let config_rel = std::path::Path::new(&path.file);
    let content = state
        .config_mgmt
        .read_config(&mod_dir, config_rel)
        .map_err(WebError::from)?;

    let server_stopped = config_server_stopped(&state).await;
    let can_edit = user.has_permission(Permission::ModsConfigEdit) && server_stopped;

    let tmpl = ConfigEditorTemplate {
        user,
        nav,
        flash,
        csrf_token,
        mod_id: path.id,
        mod_name,
        filename: path.file,
        content,
        can_edit,
        server_stopped,
    };
    Ok(Html::new(tmpl.render().map_err(WebError::from)?))
}

/// POST /mods/{id}/config/{file} — save config file
pub async fn config_save(
    state: Data<AppState>,
    req: HttpRequest,
    session: Session,
    path: Path<ConfigFilePath>,
    form: Form<SaveForm>,
) -> actix_web::Result<HttpResponse> {
    let user = require_auth(&req)?;
    require_permission(&user, Permission::ModsConfigEdit)?;
    if !crate::web::csrf::validate_token(&session, &form.csrf_token) {
        return Err(WebError::Forbidden.into());
    }

    let path = path.into_inner();
    validate_filename(&path.file)?;

    let config_rel = std::path::Path::new(&path.file).to_path_buf();
    let content = form.into_inner().content;
    crate::config_mgmt::ConfigManager::validate_config_content(&content)
        .map_err(|error| WebError::BadRequest(error.to_string()))?;
    let username = user.username.clone();
    let mod_id = path.id;
    let file = path.file.clone();
    let config_mgmt = state.config_mgmt.clone();
    let dirs = (*state.dirs).clone();
    let app_db = state.db.clone();
    let transition = crate::server_transition::acquire(&dirs)
        .await
        .map_err(WebError::from)?;
    let config = state.config_cloned();
    let prepared = prepare_config_update(&state, transition, &config, &dirs).await?;
    let changed = web::block(move || {
        publish_config_mutation(
            ConfigMutationContext {
                app_db,
                dirs,
                config_mgmt,
                prepared,
                mod_id,
                config_rel,
                author: username,
            },
            ConfigMutation::Save(content),
        )
    })
    .await
    .map_err(WebError::from)??;

    if changed {
        set_flash(
            &session,
            "Config saved. Start the server to apply the changes.",
            FlashType::Success,
        );
    } else {
        set_flash(&session, "No changes detected.", FlashType::Info);
    }

    Ok(HttpResponse::SeeOther()
        .insert_header(("Location", format!("/quma/mods/{mod_id}/config/{file}")))
        .finish())
}

/// GET /mods/{id}/config/{file}/history — config version history
pub async fn config_history(
    state: Data<AppState>,
    req: HttpRequest,
    session: Session,
    path: Path<ConfigFilePath>,
) -> actix_web::Result<Html> {
    let user = require_auth(&req)?;
    let flash = take_flash(&session);
    let csrf_token = crate::web::csrf::get_or_create_token(&session);
    let nav = NavContext::from_state(&state);
    let path = path.into_inner();

    validate_filename(&path.file)?;

    let (mod_name, mod_dir) = find_mod_dir_for_id(&state, path.id)?;
    let config_rel = std::path::Path::new(&path.file);
    let entries = state
        .config_mgmt
        .history(&mod_dir, config_rel)
        .map_err(WebError::from)?;

    let server_stopped = config_server_stopped(&state).await;
    let can_restore = user.has_permission(Permission::ModsConfigEdit) && server_stopped;

    let tmpl = ConfigHistoryTemplate {
        user,
        nav,
        flash,
        csrf_token,
        mod_id: path.id,
        mod_name,
        filename: path.file,
        entries,
        can_restore,
        server_stopped,
    };
    Ok(Html::new(tmpl.render().map_err(WebError::from)?))
}

/// GET /mods/{id}/config/{file}/history/view?rev=abc123 — view content at revision
pub async fn config_history_view(
    state: Data<AppState>,
    req: HttpRequest,
    session: Session,
    path: Path<ConfigFilePath>,
    query: Query<HistoryViewQuery>,
) -> actix_web::Result<Html> {
    let user = require_auth(&req)?;
    let flash = take_flash(&session);
    let csrf_token = crate::web::csrf::get_or_create_token(&session);
    let nav = NavContext::from_state(&state);
    let path = path.into_inner();

    validate_filename(&path.file)?;

    let (mod_name, mod_dir) = find_mod_dir_for_id(&state, path.id)?;
    let config_rel = std::path::Path::new(&path.file);
    let content = state
        .config_mgmt
        .content_at_rev(&mod_dir, config_rel, &query.rev)
        .map_err(WebError::from)?;

    let server_stopped = config_server_stopped(&state).await;
    let can_restore = user.has_permission(Permission::ModsConfigEdit) && server_stopped;

    let tmpl = ConfigHistoryViewTemplate {
        user,
        nav,
        flash,
        csrf_token,
        mod_id: path.id,
        mod_name,
        filename: path.file,
        rev: query.rev.clone(),
        content,
        can_restore,
        server_stopped,
    };
    Ok(Html::new(tmpl.render().map_err(WebError::from)?))
}

/// POST /mods/{id}/config/{file}/restore — restore to previous version
pub async fn config_restore(
    state: Data<AppState>,
    req: HttpRequest,
    session: Session,
    path: Path<ConfigFilePath>,
    form: Form<RestoreForm>,
) -> actix_web::Result<HttpResponse> {
    let user = require_auth(&req)?;
    require_permission(&user, Permission::ModsConfigEdit)?;
    if !crate::web::csrf::validate_token(&session, &form.csrf_token) {
        return Err(WebError::Forbidden.into());
    }

    let path = path.into_inner();
    validate_filename(&path.file)?;

    let config_rel = std::path::Path::new(&path.file).to_path_buf();
    let rev = form.into_inner().rev;
    let username = user.username.clone();
    let mod_id = path.id;
    let file = path.file.clone();
    let config_mgmt = state.config_mgmt.clone();
    let dirs = (*state.dirs).clone();
    let app_db = state.db.clone();
    let transition = crate::server_transition::acquire(&dirs)
        .await
        .map_err(WebError::from)?;
    let config = state.config_cloned();
    let prepared = prepare_config_update(&state, transition, &config, &dirs).await?;
    let changed = web::block(move || {
        publish_config_mutation(
            ConfigMutationContext {
                app_db,
                dirs,
                config_mgmt,
                prepared,
                mod_id,
                config_rel,
                author: username,
            },
            ConfigMutation::Restore(rev),
        )
    })
    .await
    .map_err(WebError::from)??;

    if changed {
        set_flash(
            &session,
            "Config restored. Start the server to apply the changes.",
            FlashType::Success,
        );
    } else {
        set_flash(&session, "No changes detected.", FlashType::Info);
    }

    Ok(HttpResponse::SeeOther()
        .insert_header(("Location", format!("/quma/mods/{mod_id}/config/{file}")))
        .finish())
}
