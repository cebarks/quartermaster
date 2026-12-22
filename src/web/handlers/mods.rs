use std::sync::Arc;

use actix_session::Session;
use actix_web::web::{self, Data, Form, Html, Path, Query};
use actix_web::{HttpRequest, HttpResponse};
use askama::Template;

use crate::db::addons::InstalledAddon;
use crate::db::mods::{
    InstalledFile, InstalledMod, ModDependency, ModListFilter, ModSortColumn, ModStatusFilter,
    SortDirection,
};
use crate::db::rbac::Permission;
use crate::db::users::QueueAction;
use crate::forge::models::{DependencyNode, FikaCompat};
use crate::health::IntegrityHealth;
use crate::web::auth::{require_auth, require_permission, SessionUser};
use crate::web::error::WebError;
use crate::web::flash::{set_flash, take_flash, FlashMessage, FlashType};
use crate::web::nav::NavContext;
use crate::web::state::AppState;

#[allow(unused_imports)] // Used by Askama template macro expansion
mod filters {
    pub use crate::web::template_filters::*;
}

// -- Constants --

use crate::config::{FIKA_CLIENT_FORGE_ID, FIKA_SERVER_FORGE_ID};

const INFRASTRUCTURE_FORGE_IDS: &[i64] = &[FIKA_CLIENT_FORGE_ID, FIKA_SERVER_FORGE_ID];

fn is_infrastructure_mod(forge_mod_id: i64) -> bool {
    INFRASTRUCTURE_FORGE_IDS.contains(&forge_mod_id)
}

fn open_writer_database(
    state: &AppState,
    dirs: &crate::dirs::QumaDirs,
) -> anyhow::Result<crate::db::Database> {
    let original = state.db.lock();
    Ok(original.open_worker_from(&dirs.db_path())?)
}

fn parse_mod_list_query(query: &ModListQuery) -> ModListFilter {
    let search = query
        .q
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from);

    let status = match query.status.as_deref() {
        Some("enabled") => Some(ModStatusFilter::Enabled),
        Some("disabled") => Some(ModStatusFilter::Disabled),
        _ => None,
    };

    let sort_column = match query.sort.as_deref() {
        Some("version") => ModSortColumn::Version,
        Some("files") => ModSortColumn::Files,
        Some("size") => ModSortColumn::Size,
        Some("installed") => ModSortColumn::Installed,
        _ => ModSortColumn::Name,
    };

    let sort_dir = match query.dir.as_deref() {
        Some("desc") => SortDirection::Desc,
        _ => SortDirection::Asc,
    };

    ModListFilter {
        search,
        status,
        sort_column,
        sort_dir,
    }
}

fn sort_column_str(col: ModSortColumn) -> &'static str {
    match col {
        ModSortColumn::Name => "name",
        ModSortColumn::Version => "version",
        ModSortColumn::Files => "files",
        ModSortColumn::Size => "size",
        ModSortColumn::Installed => "installed",
    }
}

fn sort_dir_str(dir: SortDirection) -> &'static str {
    match dir {
        SortDirection::Asc => "asc",
        SortDirection::Desc => "desc",
    }
}

// -- View models --

struct ModListEntry {
    mod_info: InstalledMod,
    file_count: usize,
    total_size: i64,
    addon_count: usize,
    has_client_files: bool,
    excluded_from_headless: bool,
}

impl ModListEntry {
    fn from_db_row(
        row: (InstalledMod, usize, i64),
        addon_counts: &std::collections::HashMap<i64, usize>,
        client_file_mods: &std::collections::HashSet<i64>,
        excluded_mods: &std::collections::HashSet<i64>,
    ) -> Self {
        let (mod_info, file_count, total_size) = row;
        let addon_count = addon_counts.get(&mod_info.id).copied().unwrap_or(0);
        let has_client_files = client_file_mods.contains(&mod_info.id);
        let excluded_from_headless = mod_info
            .forge_mod_id
            .is_some_and(|id| excluded_mods.contains(&id));
        ModListEntry {
            mod_info,
            file_count,
            total_size,
            addon_count,
            has_client_files,
            excluded_from_headless,
        }
    }
}

struct DepEntry {
    dep: ModDependency,
    dep_mod: Option<InstalledMod>,
}

// -- Templates --

#[derive(Template)]
#[template(path = "mods/list.html")]
struct ModListTemplate {
    user: SessionUser,
    infrastructure: Vec<ModListEntry>,
    nav: NavContext,
    mods: Vec<ModListEntry>,
    grand_total_size: i64,
    spt_version: String,
    tarkov_version: String,
    flash: Option<FlashMessage>,
    csrf_token: String,
    filter_q: String,
    filter_status: String,
    sort_column: String,
    sort_dir: String,
    has_any_mods: bool,
}

#[derive(Template)]
#[template(path = "mods/detail.html")]
struct ModDetailTemplate {
    user: SessionUser,
    mod_info: InstalledMod,
    archive_files: Vec<InstalledFile>,
    runtime_files: Vec<InstalledFile>,
    dependencies: Vec<DepEntry>,
    addons: Vec<InstalledAddon>,
    /// Pre-computed permission flags for the addon table partial.
    can_disable: bool,
    can_remove: bool,
    flash: Option<FlashMessage>,
    csrf_token: String,
    nav: NavContext,
    config_files: Vec<crate::config_mgmt::ConfigFile>,
}

#[derive(Template)]
#[template(path = "mods/partials/update_badges.html")]
struct UpdateBadgesTemplate {
    updates_available: usize,
}

#[derive(Template)]
#[template(path = "mods/partials/dependency_tree.html")]
struct DependencyTreeTemplate {
    deps: Vec<DependencyNode>,
    unavailable: bool,
}

struct UpdateStatusEntry {
    db_id: i64,
    installed_version: String,
    new_version: Option<String>,
    csrf_token: String,
}

#[derive(Template)]
#[template(path = "mods/partials/update_status.html")]
struct UpdateStatusTemplate {
    entries: Vec<UpdateStatusEntry>,
}

struct UpdatesCarouselEntry {
    db_id: i64,
    source_link: Option<String>,
    name: String,
    current_version: String,
    new_version: String,
    update_reason: String,
    spt_version: Option<String>,
    fika_compat: Option<String>,
    download_size: Option<i64>,
    csrf_token: String,
}

#[derive(Template)]
#[template(path = "mods/partials/updates_carousel.html")]
struct UpdatesCarouselTemplate {
    user: SessionUser,
    entry: Option<UpdatesCarouselEntry>,
    total: usize,
    index: usize,
    prev_index: usize,
    next_index: usize,
    csrf_token: String,
}

#[derive(serde::Deserialize)]
pub struct CarouselQuery {
    index: Option<usize>,
}

#[derive(Template)]
#[template(path = "mods/partials/list_body.html")]
struct ListBodyTemplate {
    user: SessionUser,
    mods: Vec<ModListEntry>,
    grand_total_size: i64,
    csrf_token: String,
    sort_column: String,
    sort_dir: String,
}

// -- Form structs --

#[derive(serde::Deserialize)]
pub struct InstallForm {
    mod_ref: String,
    csrf_token: String,
    #[serde(default)]
    version_id: Option<String>,
}

#[derive(serde::Deserialize)]
pub struct ModSearchQuery {
    pub q: Option<String>,
}

#[derive(serde::Deserialize)]
pub struct ModListQuery {
    pub q: Option<String>,
    pub status: Option<String>,
    pub sort: Option<String>,
    pub dir: Option<String>,
}

#[derive(Template)]
#[template(path = "mods/partials/install_search_results.html")]
struct InstallSearchResultsTemplate {
    results: Vec<crate::web::handlers::common::ForgeSearchResult>,
    error: Option<String>,
}

#[derive(Template)]
#[template(path = "mods/partials/compat_badge.html")]
struct CompatBadgeTemplate {
    status: String,
}

#[derive(Template)]
#[template(path = "mods/partials/version_list.html")]
struct VersionListTemplate {
    versions: Vec<crate::forge::models::ForgeVersion>,
    compatible_ids: std::collections::HashSet<i64>,
    show_all: bool,
    selected_version_id: Option<i64>,
}

#[derive(serde::Deserialize)]
pub struct VersionsQuery {
    #[serde(default)]
    all: bool,
}

#[derive(serde::Deserialize)]
pub struct DepTreeQuery {
    #[serde(rename = "mod")]
    mod_id: Option<i64>,
    ver: Option<String>,
    ver_id: Option<i64>,
}

// -- Helpers --

fn empty_carousel(user: SessionUser, csrf_token: String) -> UpdatesCarouselTemplate {
    UpdatesCarouselTemplate {
        user,
        entry: None,
        total: 0,
        index: 0,
        prev_index: 0,
        next_index: 0,
        csrf_token,
    }
}

/// Fetch installed mods from the DB (async-safe via web::block).
async fn list_installed_mods(
    db: std::sync::Arc<parking_lot::Mutex<crate::db::Database>>,
) -> Result<Vec<InstalledMod>, WebError> {
    web::block(move || {
        let db = db.lock();
        db.list_mods()
    })
    .await
    .map_err(WebError::from)?
    .map_err(WebError::from)
}

/// Fetch updates data from cache or Forge API.
async fn get_or_fetch_updates(
    state: &Data<AppState>,
    installed: &[InstalledMod],
) -> Option<crate::forge::models::UpdatesResponseData> {
    if let Some(cached) = state.update_cache.get() {
        return Some(cached);
    }
    let check_list: Vec<(i64, String)> = installed
        .iter()
        .filter_map(|m| m.forge_mod_id.map(|id| (id, m.version.clone())))
        .collect();
    match state
        .forge
        .check_updates(&check_list, &state.spt_info.spt_version)
        .await
    {
        Ok(data) => {
            state.update_cache.set(data.clone());
            Some(data)
        }
        Err(_) => None,
    }
}

/// Check if a mod operation should be queued (server running + queue enabled).
async fn should_queue_operation(state: &Data<AppState>) -> bool {
    let config = state.config_cloned();
    crate::queue::should_queue(&config, false, &state.dirs, state.container_mgr.as_deref())
        .await
        .unwrap_or(false)
}

/// Try to queue a mod operation. Returns Ok(Some(response)) if queued (caller should return),
/// Ok(None) if not queued (caller should proceed with immediate operation).
async fn try_queue_mod_op(
    state: &Data<AppState>,
    session: &Session,
    action: QueueAction,
    forge_mod_id: i64,
    version_id: Option<i64>,
    mod_name: &str,
    redirect_url: &str,
) -> Result<Option<HttpResponse>, WebError> {
    if !should_queue_operation(state).await {
        return Ok(None);
    }

    // Check if already queued
    {
        let db = state.db.lock();
        if db.has_pending_op(forge_mod_id, action)? {
            let action_str = match action {
                QueueAction::Install => "install",
                QueueAction::Update => "update",
                QueueAction::Remove => "removal",
            };
            set_flash(
                session,
                &format!("This mod is already queued for {action_str}"),
                FlashType::Warning,
            );
            return Ok(Some(
                HttpResponse::SeeOther()
                    .insert_header(("Location", redirect_url))
                    .finish(),
            ));
        }
    }

    match action {
        QueueAction::Remove => {
            // Remove doesn't need downloading
            let db = state.db.clone();
            let mod_name_owned = mod_name.to_string();
            match web::block(move || {
                let db = db.lock();
                db.insert_pending_op(&crate::db::users::InsertPendingOp {
                    action: QueueAction::Remove,
                    forge_mod_id: Some(forge_mod_id),
                    forge_version_id: None,
                    mod_name: &mod_name_owned,
                    metadata: None,
                    queued_by: None,
                    item_type: "mod",
                    forge_addon_id: None,
                    archive_path: None,
                    source: "forge",
                    source_url: None,
                })
            })
            .await
            {
                Ok(Ok(_)) => {
                    set_flash(session, "Mod queued for removal", FlashType::Success);
                }
                Ok(Err(rusqlite::Error::SqliteFailure(err, _)))
                    if err.extended_code == rusqlite::ffi::SQLITE_CONSTRAINT_UNIQUE =>
                {
                    set_flash(
                        session,
                        "This mod removal is already queued",
                        FlashType::Info,
                    );
                }
                Ok(Err(e)) => return Err(WebError::from(e)),
                Err(e) => return Err(WebError::from(e)),
            }
        }
        QueueAction::Install => {
            let version_id = version_id.ok_or(WebError::BadRequest("missing version_id".into()))?;
            let result = crate::queue::stage_and_queue_mod(
                &state.forge,
                &state.db,
                &state.dirs,
                &crate::queue::StageRequest {
                    forge_mod_id,
                    version_id,
                    mod_name,
                    slug: None,
                    queued_by: None,
                    metadata: None,
                },
            )
            .await
            .map_err(WebError::from)?;

            if result.dep_count > 0 {
                set_flash(
                    session,
                    &format!(
                        "Mod queued for install (+ {} dependency/ies)",
                        result.dep_count
                    ),
                    FlashType::Success,
                );
            } else {
                set_flash(session, "Mod queued for install", FlashType::Success);
            }
        }
        QueueAction::Update => {
            let version_id = version_id.ok_or(WebError::BadRequest("missing version_id".into()))?;
            let result = crate::queue::stage_and_queue_update(
                &state.forge,
                &state.db,
                &state.dirs,
                forge_mod_id,
                version_id,
                mod_name,
                None,
            )
            .await
            .map_err(WebError::from)?;

            if result.dep_count > 0 {
                set_flash(
                    session,
                    &format!("Update queued (+ {} new dependency/ies)", result.dep_count),
                    FlashType::Success,
                );
            } else {
                set_flash(session, "Update queued", FlashType::Success);
            }
        }
    }

    Ok(Some(
        HttpResponse::SeeOther()
            .insert_header(("Location", redirect_url))
            .finish(),
    ))
}

/// Try to queue an addon operation. Returns Ok(Some(response)) if queued,
/// Ok(None) if not queued.
#[allow(clippy::too_many_arguments)]
async fn try_queue_addon_op(
    state: &Data<AppState>,
    session: &Session,
    user: &SessionUser,
    action: QueueAction,
    forge_addon_id: i64,
    version_id: Option<i64>,
    addon_name: &str,
    parent_forge_mod_id: i64,
    redirect_url: &str,
) -> Result<Option<HttpResponse>, WebError> {
    if !should_queue_operation(state).await {
        return Ok(None);
    }

    // Check if already queued
    {
        let db = state.db.lock();
        if db.has_pending_addon_op(forge_addon_id, action)? {
            let action_str = match action {
                QueueAction::Install => "install",
                QueueAction::Update => "update",
                QueueAction::Remove => "removal",
            };
            set_flash(
                session,
                &format!("This addon is already queued for {action_str}"),
                FlashType::Warning,
            );
            return Ok(Some(
                HttpResponse::SeeOther()
                    .insert_header(("Location", redirect_url))
                    .finish(),
            ));
        }
    }

    match action {
        QueueAction::Remove => {
            // No download needed for remove
            let db = state.db.clone();
            let addon_name_owned = addon_name.to_string();
            let username = user.username.clone();
            match web::block(move || {
                let db = db.lock();
                db.insert_pending_op(&crate::db::users::InsertPendingOp {
                    action: QueueAction::Remove,
                    forge_mod_id: None,
                    forge_version_id: None,
                    mod_name: &addon_name_owned,
                    metadata: None,
                    queued_by: Some(&username),
                    item_type: "addon",
                    forge_addon_id: Some(forge_addon_id),
                    archive_path: None,
                    source: "forge",
                    source_url: None,
                })
            })
            .await
            {
                Ok(Ok(_)) => {
                    set_flash(session, "Addon queued for removal", FlashType::Success);
                }
                Ok(Err(rusqlite::Error::SqliteFailure(err, _)))
                    if err.extended_code == rusqlite::ffi::SQLITE_CONSTRAINT_UNIQUE =>
                {
                    set_flash(
                        session,
                        "This addon removal is already queued",
                        FlashType::Info,
                    );
                }
                Ok(Err(e)) => return Err(WebError::from(e)),
                Err(e) => return Err(WebError::from(e)),
            }
        }
        QueueAction::Install | QueueAction::Update => {
            let version_id = version_id.ok_or(WebError::BadRequest("missing version_id".into()))?;
            crate::queue::stage_and_queue_addon(
                &state.forge,
                &state.db,
                &state.dirs,
                action,
                forge_addon_id,
                version_id,
                addon_name,
                parent_forge_mod_id,
                Some(&user.username),
            )
            .await
            .map_err(WebError::from)?;

            let msg = match action {
                QueueAction::Install => "Addon queued for install",
                QueueAction::Update => "Addon update queued",
                _ => unreachable!(),
            };
            set_flash(session, msg, FlashType::Success);
        }
    }

    Ok(Some(
        HttpResponse::SeeOther()
            .insert_header(("Location", redirect_url))
            .finish(),
    ))
}

// -- Handlers --

pub async fn list_mods(
    state: Data<AppState>,
    req: HttpRequest,
    session: Session,
    query: Query<ModListQuery>,
) -> actix_web::Result<Html> {
    let user = require_auth(&req)?;
    let flash = take_flash(&session);
    let csrf_token = crate::web::csrf::get_or_create_token(&session);
    let filter = parse_mod_list_query(&query);
    let filter_q = query.q.clone().unwrap_or_default();
    let filter_status = query.status.clone().unwrap_or_else(|| "all".to_string());
    let sc = sort_column_str(filter.sort_column).to_string();
    let sd = sort_dir_str(filter.sort_dir).to_string();
    let db = state.db.clone();

    let (all_unfiltered, filtered_entries, addon_counts, all_files, excluded_mods) =
        web::block(move || {
            let db = db.lock();
            let all = db.list_mods_with_file_counts()?;
            let filtered = db.list_mods_filtered(&filter)?;
            let addon_counts = db.count_addons_by_mod()?;
            let files = db.get_all_tracked_files()?;
            // build set of mod IDs excluded from headless
            let excluded: std::collections::HashSet<i64> = all
                .iter()
                .filter(|(m, _, _)| crate::ops::is_excluded_from_headless(&db, m.id))
                .filter_map(|(m, _, _)| m.forge_mod_id)
                .collect();
            Ok::<_, anyhow::Error>((all, filtered, addon_counts, files, excluded))
        })
        .await
        .map_err(WebError::from)?
        .map_err(WebError::from)?;

    // ponytail: build set of mod IDs with client files
    let client_file_mods: std::collections::HashSet<i64> = all_files
        .into_iter()
        .filter(|f| crate::ops::is_client_file(&f.file_path))
        .filter_map(|f| f.mod_id)
        .collect();

    let all_entries: Vec<ModListEntry> = all_unfiltered
        .into_iter()
        .map(|row| ModListEntry::from_db_row(row, &addon_counts, &client_file_mods, &excluded_mods))
        .collect();

    let (infrastructure, non_infra): (Vec<_>, Vec<_>) = all_entries
        .into_iter()
        .partition(|e| e.mod_info.forge_mod_id.is_some_and(is_infrastructure_mod));

    let has_any_mods = !non_infra.is_empty();

    let mods: Vec<ModListEntry> = filtered_entries
        .into_iter()
        .map(|row| ModListEntry::from_db_row(row, &addon_counts, &client_file_mods, &excluded_mods))
        .filter(|e| !e.mod_info.forge_mod_id.is_some_and(is_infrastructure_mod))
        .collect();

    let grand_total_size: i64 = mods.iter().map(|m| m.total_size).sum();

    let tmpl = ModListTemplate {
        user,
        infrastructure,
        nav: NavContext::from_state(&state),
        mods,
        grand_total_size,
        spt_version: state.spt_info.spt_version.clone(),
        tarkov_version: state.spt_info.tarkov_version.clone(),
        flash,
        csrf_token,
        filter_q,
        filter_status,
        sort_column: sc,
        sort_dir: sd,
        has_any_mods,
    };
    Ok(Html::new(tmpl.render().map_err(WebError::from)?))
}

pub async fn mod_detail(
    state: Data<AppState>,
    req: HttpRequest,
    session: Session,
    path: Path<i64>,
) -> actix_web::Result<Html> {
    let user = require_auth(&req)?;
    let flash = take_flash(&session);
    let csrf_token = crate::web::csrf::get_or_create_token(&session);
    let mod_id = path.into_inner();
    let db = state.db.clone();

    let (mod_info, archive_files, runtime_files, dependencies, addons) = web::block(move || {
        let db = db.lock();
        let mod_info = db
            .get_mod(mod_id)?
            .ok_or_else(|| anyhow::anyhow!("mod not found"))?;
        let all_files = db.get_files_for_mod(mod_id)?;
        let (archive_files, runtime_files): (Vec<_>, Vec<_>) =
            all_files.into_iter().partition(|f| f.source != "runtime");
        let deps = db.get_dependencies(mod_id)?;
        let mut dep_entries = Vec::new();
        for dep in deps {
            let dep_mod = match dep.depends_on_mod_id {
                Some(id) => db.get_mod(id)?,
                None => None,
            };
            dep_entries.push(DepEntry { dep, dep_mod });
        }
        let addons = db.list_addons_for_mod(mod_id)?;
        Ok::<_, anyhow::Error>((mod_info, archive_files, runtime_files, dep_entries, addons))
    })
    .await
    .map_err(WebError::from)?
    .map_err(WebError::from)?;

    let nav = NavContext::from_state(&state);
    let can_disable = user.can("mods.disable");
    let can_remove = user.can("mods.remove");

    let config_files = state
        .config_mgmt
        .find_mod_dir(&mod_info.name)
        .ok()
        .flatten()
        .and_then(|dir| {
            let config_dir = state.dirs.server_mods_dir().ok()?.join(&dir).join("config");
            if config_dir.is_dir() {
                let mut files = Vec::new();
                crate::config_mgmt::ConfigManager::scan_config_dir(
                    &config_dir,
                    &config_dir,
                    &mut files,
                )
                .ok();
                Some(files)
            } else {
                None
            }
        })
        .unwrap_or_default();

    let tmpl = ModDetailTemplate {
        user,
        mod_info,
        archive_files,
        runtime_files,
        dependencies,
        addons,
        can_disable,
        can_remove,
        flash,
        csrf_token,
        nav,
        config_files,
    };
    Ok(Html::new(tmpl.render().map_err(WebError::from)?))
}

pub async fn check_updates_partial(
    state: Data<AppState>,
    req: HttpRequest,
) -> actix_web::Result<Html> {
    let _user = require_auth(&req)?;
    // No capability check — dashboard shows update badges to all users.
    let installed = list_installed_mods(state.db.clone()).await?;
    let installed: Vec<InstalledMod> = if state.config_cloned().update_disabled_mods {
        installed
    } else {
        installed.into_iter().filter(|m| !m.disabled).collect()
    };

    let updates_available = if !installed.is_empty() {
        let updates_data = match get_or_fetch_updates(&state, &installed).await {
            Some(data) => data,
            None => {
                let tmpl = UpdateBadgesTemplate {
                    updates_available: 0,
                };
                return Ok(Html::new(tmpl.render().map_err(WebError::from)?));
            }
        };

        let mods_with_candidates: Vec<_> = installed
            .iter()
            .filter(|m| {
                updates_data.updates.iter().any(|u| {
                    m.forge_mod_id == Some(u.current_version.mod_id)
                        && u.recommended_version.version != m.version
                })
            })
            .collect();

        let version_futures = mods_with_candidates.iter().filter_map(|m| {
            m.forge_mod_id.map(|forge_id| {
                state
                    .forge
                    .get_versions(forge_id, Some(&state.spt_info.spt_version))
            })
        });
        let results = futures_util::future::join_all(version_futures).await;

        let forge_count = mods_with_candidates
            .iter()
            .zip(results)
            .filter(|(m, result)| {
                result
                    .as_ref()
                    .ok()
                    .and_then(|versions| versions.iter().max_by_key(|v| v.id))
                    .map(|v| &v.version)
                    .is_some_and(|v| v != &m.version)
            })
            .count();

        // Count GitHub-sourced mods with available updates too.
        let mut github_count = 0;
        for m in &installed {
            if github_update(m).await.is_some() {
                github_count += 1;
            }
        }

        forge_count + github_count
    } else {
        0
    };

    let tmpl = UpdateBadgesTemplate { updates_available };
    Ok(Html::new(tmpl.render().map_err(WebError::from)?))
}

pub async fn refresh_updates(
    state: Data<AppState>,
    req: HttpRequest,
) -> actix_web::Result<HttpResponse> {
    let user = require_auth(&req)?;
    require_permission(&user, Permission::ModsUpdate)?;
    state.update_cache.invalidate();
    Ok(HttpResponse::NoContent().finish())
}

pub async fn update_status_partial(
    state: Data<AppState>,
    req: HttpRequest,
    session: Session,
) -> actix_web::Result<Html> {
    let user = require_auth(&req)?;
    require_permission(&user, Permission::ModsUpdate)?;
    let csrf_token = crate::web::csrf::get_or_create_token(&session);

    let installed = list_installed_mods(state.db.clone()).await?;
    let installed: Vec<InstalledMod> = if state.config_cloned().update_disabled_mods {
        installed
    } else {
        installed.into_iter().filter(|m| !m.disabled).collect()
    };

    if installed.is_empty() {
        let tmpl = UpdateStatusTemplate { entries: vec![] };
        return Ok(Html::new(tmpl.render().map_err(WebError::from)?));
    }

    let updates_data = match get_or_fetch_updates(&state, &installed).await {
        Some(data) => data,
        None => {
            let entries = installed
                .iter()
                .map(|m| UpdateStatusEntry {
                    db_id: m.id,
                    installed_version: m.version.clone(),
                    new_version: None,
                    csrf_token: csrf_token.clone(),
                })
                .collect();
            let tmpl = UpdateStatusTemplate { entries };
            return Ok(Html::new(tmpl.render().map_err(WebError::from)?));
        }
    };

    let needs_check: Vec<usize> = installed
        .iter()
        .enumerate()
        .filter(|(_, m)| {
            updates_data.updates.iter().any(|u| {
                m.forge_mod_id == Some(u.current_version.mod_id)
                    && u.recommended_version.version != m.version
            })
        })
        .map(|(i, _)| i)
        .collect();

    let version_futures = needs_check.iter().filter_map(|&i| {
        let m = &installed[i];
        m.forge_mod_id.map(|forge_id| {
            state
                .forge
                .get_versions(forge_id, Some(&state.spt_info.spt_version))
        })
    });
    let version_results = futures_util::future::join_all(version_futures).await;

    let mut version_map: std::collections::HashMap<usize, Option<String>> =
        std::collections::HashMap::new();
    for (&idx, result) in needs_check.iter().zip(version_results) {
        let new_ver = result
            .ok()
            .and_then(|versions| {
                versions
                    .iter()
                    .max_by_key(|v| v.id)
                    .map(|v| v.version.clone())
            })
            .filter(|v| v != &installed[idx].version);
        version_map.insert(idx, new_ver);
    }

    // GitHub-sourced mods aren't in the Forge response — check their repos too.
    for (i, m) in installed.iter().enumerate() {
        if let Some(rel) = github_update(m).await {
            version_map.insert(i, Some(rel.version));
        }
    }

    let entries: Vec<_> = installed
        .iter()
        .enumerate()
        .map(|(i, m)| UpdateStatusEntry {
            db_id: m.id,
            installed_version: m.version.clone(),
            new_version: version_map.get(&i).and_then(|v| v.clone()),
            csrf_token: csrf_token.clone(),
        })
        .collect();

    let tmpl = UpdateStatusTemplate { entries };
    Ok(Html::new(tmpl.render().map_err(WebError::from)?))
}

pub async fn updates_carousel_partial(
    state: Data<AppState>,
    req: HttpRequest,
    session: Session,
    query: Query<CarouselQuery>,
) -> actix_web::Result<Html> {
    let user = require_auth(&req)?;
    require_permission(&user, Permission::ModsUpdate)?;
    let csrf_token = crate::web::csrf::get_or_create_token(&session);
    let index = query.index.unwrap_or(0);

    let installed = list_installed_mods(state.db.clone()).await?;
    let installed: Vec<InstalledMod> = if state.config_cloned().update_disabled_mods {
        installed
    } else {
        installed.into_iter().filter(|m| !m.disabled).collect()
    };

    if installed.is_empty() {
        let tmpl = empty_carousel(user, csrf_token);
        return Ok(Html::new(tmpl.render().map_err(WebError::from)?));
    }

    let updates_data = match get_or_fetch_updates(&state, &installed).await {
        Some(data) => data,
        None => {
            let tmpl = empty_carousel(user, csrf_token);
            return Ok(Html::new(tmpl.render().map_err(WebError::from)?));
        }
    };

    // Match update entries to installed mods, filtering to those with real updates
    let mut updatable: Vec<(
        &crate::db::mods::InstalledMod,
        Option<&crate::forge::models::UpdateEntry>,
    )> = installed
        .iter()
        .filter_map(|m| {
            updates_data
                .updates
                .iter()
                .find(|u| {
                    m.forge_mod_id == Some(u.current_version.mod_id)
                        && u.recommended_version.version != m.version
                })
                .map(|u| (m, Some(u)))
        })
        .collect();

    // GitHub-sourced mods have no Forge entry — check their repos so they appear here too.
    for m in &installed {
        if github_update(m).await.is_some() {
            updatable.push((m, None));
        }
    }
    updatable.sort_by_key(|a| a.0.name.to_lowercase());

    let total = updatable.len();

    if total == 0 {
        let tmpl = empty_carousel(user, csrf_token);
        return Ok(Html::new(tmpl.render().map_err(WebError::from)?));
    }

    let clamped_index = index % total;
    let (m, maybe_u) = updatable[clamped_index];

    let entry = match maybe_u {
        Some(u) => {
            let fika_compat = u
                .recommended_version
                .fika_compatibility
                .as_ref()
                .map(|f| match f {
                    FikaCompat::Compatible => "compatible".to_string(),
                    FikaCompat::Incompatible => "incompatible".to_string(),
                    FikaCompat::Unknown => "unknown".to_string(),
                });

            let forge_mod_id = m
                .forge_mod_id
                .ok_or(WebError::BadRequest("Mod has no Forge ID".to_string()))?;

            let spt_version = match state
                .forge
                .get_versions(forge_mod_id, Some(&state.spt_info.spt_version))
                .await
            {
                Ok(versions) => versions
                    .iter()
                    .find(|v| v.version == u.recommended_version.version)
                    .and_then(|v| v.spt_version.clone()),
                Err(_) => None,
            };

            UpdatesCarouselEntry {
                db_id: m.id,
                source_link: m
                    .slug
                    .as_ref()
                    .map(|slug| format!("https://sp-mod.com/mod/{forge_mod_id}/{slug}")),
                name: m.name.clone(),
                current_version: m.version.clone(),
                new_version: u.recommended_version.version.clone(),
                update_reason: u.update_reason.clone(),
                spt_version,
                fika_compat,
                download_size: u.recommended_version.content_length.map(|s| s as i64),
                csrf_token: csrf_token.clone(),
            }
        }
        None => {
            let rel = github_update(m).await.ok_or(WebError::NotFound)?;
            UpdatesCarouselEntry {
                db_id: m.id,
                source_link: m.source_url.as_deref().and_then(|u| {
                    crate::github::parse_release_url(u).map(|r| {
                        format!("https://github.com/{}/{}/releases/latest", r.owner, r.repo)
                    })
                }),
                name: m.name.clone(),
                current_version: m.version.clone(),
                new_version: rel.version,
                update_reason: "newer_release_on_github".to_string(),
                spt_version: None,
                fika_compat: None,
                download_size: None,
                csrf_token: csrf_token.clone(),
            }
        }
    };

    let prev_index = if clamped_index == 0 {
        total - 1
    } else {
        clamped_index - 1
    };
    let next_index = if clamped_index + 1 >= total {
        0
    } else {
        clamped_index + 1
    };

    let tmpl = UpdatesCarouselTemplate {
        user,
        entry: Some(entry),
        total,
        index: clamped_index,
        prev_index,
        next_index,
        csrf_token,
    };
    Ok(Html::new(tmpl.render().map_err(WebError::from)?))
}

pub async fn dep_tree_partial(
    state: Data<AppState>,
    query: Query<DepTreeQuery>,
    req: HttpRequest,
) -> actix_web::Result<Html> {
    let user = require_auth(&req)?;
    require_permission(&user, Permission::ModsInstall)?;

    let render = |deps, unavailable| {
        let tmpl = DependencyTreeTemplate { deps, unavailable };
        Ok(Html::new(tmpl.render().map_err(WebError::from)?))
    };

    let mod_id = match query.mod_id {
        Some(id) => id,
        None => return render(vec![], false),
    };

    let ver = match (&query.ver, query.ver_id) {
        (Some(v), _) => v.clone(),
        (None, Some(ver_id)) => {
            let versions = match state.forge.get_versions(mod_id, None).await {
                Ok(v) => v,
                Err(err) => {
                    tracing::warn!(%err, mod_id, "Dependency preview version lookup failed");
                    return render(vec![], true);
                }
            };
            match versions.iter().find(|v| v.id == ver_id) {
                Some(v) => v.version.clone(),
                None => return render(vec![], true),
            }
        }
        _ => return render(vec![], false),
    };

    match state
        .forge
        .get_dependencies(&[(&mod_id.to_string(), &ver)], &state.spt_info.spt_version)
        .await
    {
        Ok(deps) => render(deps, false),
        Err(err) => {
            tracing::warn!(%err, mod_id, "Dependency preview lookup failed");
            render(vec![], true)
        }
    }
}

pub async fn search_mods(
    state: Data<AppState>,
    req: HttpRequest,
    query: Query<ModSearchQuery>,
) -> actix_web::Result<Html> {
    let user = require_auth(&req)?;
    require_permission(&user, Permission::ModsInstall)?;
    let q = query.q.as_deref().unwrap_or("");

    let (results, error) = crate::web::handlers::common::forge_search(&state.forge, q).await;
    let tmpl = InstallSearchResultsTemplate { results, error };
    Ok(Html::new(tmpl.render().map_err(WebError::from)?))
}

pub async fn compat_check(
    state: Data<AppState>,
    req: HttpRequest,
    path: Path<i64>,
) -> actix_web::Result<Html> {
    let user = require_auth(&req)?;
    require_permission(&user, Permission::ModsInstall)?;
    let mod_id = path.into_inner();

    let status = match state
        .forge
        .get_versions(mod_id, Some(&state.spt_info.spt_version))
        .await
    {
        Ok(versions) if !versions.is_empty() => "compatible".to_string(),
        Ok(_) => "incompatible".to_string(),
        Err(_) => "unknown".to_string(),
    };

    let tmpl = CompatBadgeTemplate { status };
    Ok(Html::new(tmpl.render().map_err(WebError::from)?))
}

pub async fn mod_versions(
    state: Data<AppState>,
    req: HttpRequest,
    path: Path<i64>,
    query: Query<VersionsQuery>,
) -> actix_web::Result<Html> {
    let user = require_auth(&req)?;
    require_permission(&user, Permission::ModsInstall)?;
    let mod_id = path.into_inner();
    let show_all = query.all;

    let compatible = state
        .forge
        .get_versions(mod_id, Some(&state.spt_info.spt_version))
        .await
        .unwrap_or_default();
    let compatible_ids: std::collections::HashSet<i64> = compatible.iter().map(|v| v.id).collect();

    let versions = if show_all {
        state
            .forge
            .get_versions(mod_id, None)
            .await
            .unwrap_or_default()
    } else {
        compatible
    };

    let selected_version_id = crate::forge::models::latest_version(&versions).map(|v| v.id);

    let tmpl = VersionListTemplate {
        versions,
        compatible_ids,
        show_all,
        selected_version_id,
    };
    Ok(Html::new(tmpl.render().map_err(WebError::from)?))
}

async fn install_mod_from_url(
    url: &str,
    state: &Data<AppState>,
    session: &Session,
) -> actix_web::Result<HttpResponse> {
    let mod_name = crate::ops::derive_name_from_url(url);

    // Check name collision
    {
        let db = state.db.clone();
        let name_check = mod_name.clone();
        let exists = web::block(move || {
            let db = db.lock();
            db.get_mod_by_name_or_slug(&name_check)
        })
        .await
        .map_err(WebError::from)?
        .map_err(WebError::from)?;

        if exists.is_some() {
            set_flash(
                session,
                &format!("A mod named '{mod_name}' is already installed"),
                FlashType::Error,
            );
            return Ok(HttpResponse::SeeOther()
                .insert_header(("Location", "/quma/mods"))
                .finish());
        }
    }

    // Queue if server running
    if should_queue_operation(state).await {
        // Check for duplicate URL operation
        let db_check = state.db.clone();
        let url_check = url.to_string();
        let already_queued = web::block(move || {
            let db = db_check.lock();
            db.has_pending_url_op(&url_check, crate::db::users::QueueAction::Install)
        })
        .await
        .map_err(WebError::from)?
        .map_err(WebError::from)?;

        if already_queued {
            set_flash(
                session,
                "This URL is already queued for installation",
                FlashType::Info,
            );
            return Ok(HttpResponse::SeeOther()
                .insert_header(("Location", "/quma/mods"))
                .finish());
        }

        let queue_dir = state.dirs.queue_dir();
        let _ = std::fs::create_dir_all(&queue_dir);

        let timestamp = chrono::Utc::now().format("%Y%m%d%H%M%S");
        let extension = if url.ends_with(".7z") { "7z" } else { "zip" };
        let dest = queue_dir.join(format!("{timestamp}-{mod_name}.{extension}"));

        // Download eagerly
        if let Err(e) = state.forge.download_file(url, &dest).await {
            set_flash(
                session,
                &format!("Failed to download: {e}"),
                FlashType::Error,
            );
            return Ok(HttpResponse::SeeOther()
                .insert_header(("Location", "/quma/mods"))
                .finish());
        }

        let db = state.db.clone();
        let mod_name_q = mod_name.clone();
        let dest_str = dest.to_string_lossy().to_string();
        let url_owned = url.to_string();
        match web::block(move || {
            let db = db.lock();
            db.insert_pending_op(&crate::db::users::InsertPendingOp {
                action: crate::db::users::QueueAction::Install,
                forge_mod_id: None,
                forge_version_id: None,
                mod_name: &mod_name_q,
                metadata: None,
                queued_by: None,
                item_type: "mod",
                forge_addon_id: None,
                archive_path: Some(&dest_str),
                source: "url",
                source_url: Some(&url_owned),
            })
        })
        .await
        {
            Ok(Ok(_)) => {
                set_flash(
                    session,
                    "Mod queued for install from URL",
                    FlashType::Success,
                );
            }
            Ok(Err(rusqlite::Error::SqliteFailure(err, msg)))
                if err.extended_code == rusqlite::ffi::SQLITE_CONSTRAINT_UNIQUE =>
            {
                set_flash(
                    session,
                    msg.as_deref().unwrap_or("Operation already queued"),
                    FlashType::Info,
                );
            }
            Ok(Err(e)) => return Err(WebError::from(e).into()),
            Err(e) => return Err(WebError::from(e).into()),
        }

        return Ok(HttpResponse::SeeOther()
            .insert_header(("Location", "/quma/mods"))
            .finish());
    }

    // Direct install via background task
    let forge = state.forge.clone();
    let dirs = Arc::clone(&state.dirs);
    let db = state.db.clone();
    let config = state.config_cloned();
    let container_mgr = state.container_mgr.clone();
    let url_owned = url.to_string();
    let mod_name_task = mod_name.clone();
    let update_cache = state.update_cache.clone();
    let state_clone = state.clone();

    // ponytail: use 0 as placeholder forge_mod_id for URL installs
    let task_id = match state
        .tasks
        .start_if_not_running("Installing (URL)", &mod_name, 0)
    {
        Some(id) => id,
        None => {
            set_flash(session, "An install is already running", FlashType::Warning);
            return Ok(HttpResponse::SeeOther()
                .insert_header(("Location", "/quma/mods"))
                .finish());
        }
    };
    let tasks = state.tasks.clone();

    tokio::spawn(async move {
        let result = crate::web::install::web_install_from_url(
            &forge,
            &db,
            &dirs,
            &config,
            container_mgr.as_deref(),
            &url_owned,
            &mod_name_task,
        )
        .await;

        match result {
            Ok(_) => {
                tracing::info!(url = url_owned, "mod installed from URL successfully");
                state_clone.refresh_svm();
                update_cache.invalidate();
                state_clone.regenerate_convoy();
                state_clone.clear_fika_items();
                tasks.complete(task_id, "Mod installed from URL".to_string());
            }
            Err(e) => {
                tracing::error!(url = url_owned, err = %e, "URL install failed");
                tasks.fail(task_id, format!("Install failed: {e}"));
            }
        }
    });

    set_flash(
        session,
        &format!("Installing {mod_name} from URL..."),
        FlashType::Success,
    );
    Ok(HttpResponse::SeeOther()
        .insert_header(("Location", "/quma/mods"))
        .finish())
}

pub async fn install_mod(
    form: Form<InstallForm>,
    state: Data<AppState>,
    req: HttpRequest,
    session: Session,
) -> actix_web::Result<HttpResponse> {
    let user = require_auth(&req)?;
    require_permission(&user, Permission::ModsInstall)?;
    if !crate::web::csrf::validate_token(&session, &form.csrf_token) {
        return Err(WebError::Forbidden.into());
    }
    let mod_ref = form.mod_ref.trim();

    if mod_ref.is_empty() {
        set_flash(&session, "Mod reference is required", FlashType::Error);
        return Ok(HttpResponse::SeeOther()
            .insert_header(("Location", "/quma/mods"))
            .finish());
    }

    // URL install — skip Forge resolution entirely
    if mod_ref.starts_with("http://") || mod_ref.starts_with("https://") {
        return install_mod_from_url(mod_ref, &state, &session).await;
    }

    let mod_id: i64 = match mod_ref.parse() {
        Ok(id) => id,
        Err(_) => match state.forge.search_mods(mod_ref).await {
            Ok(results) if results.len() == 1 => results[0].id,
            Ok(results) if results.is_empty() => {
                set_flash(
                    &session,
                    &format!("No mods found matching '{mod_ref}'"),
                    FlashType::Error,
                );
                return Ok(HttpResponse::SeeOther()
                    .insert_header(("Location", "/quma/mods"))
                    .finish());
            }
            Ok(_) => {
                set_flash(
                    &session,
                    &format!("Multiple mods match '{mod_ref}' — use a Forge mod ID instead"),
                    FlashType::Error,
                );
                return Ok(HttpResponse::SeeOther()
                    .insert_header(("Location", "/quma/mods"))
                    .finish());
            }
            Err(_) => {
                set_flash(
                    &session,
                    "Failed to search mods. Please try again.",
                    FlashType::Error,
                );
                return Ok(HttpResponse::SeeOther()
                    .insert_header(("Location", "/quma/mods"))
                    .finish());
            }
        },
    };

    let versions = match state
        .forge
        .get_versions(mod_id, Some(&state.spt_info.spt_version))
        .await
    {
        Ok(v) => v,
        Err(e) => {
            tracing::warn!(mod_id, err = %e, "failed to fetch versions");
            set_flash(
                &session,
                "Could not fetch mod versions. Please try again.",
                FlashType::Error,
            );
            return Ok(HttpResponse::SeeOther()
                .insert_header(("Location", "/quma/mods"))
                .finish());
        }
    };

    let requested_version_id: Option<i64> = form
        .version_id
        .as_deref()
        .filter(|s| !s.is_empty())
        .and_then(|s| s.parse().ok());

    let version: crate::forge::models::ForgeVersion = if let Some(vid) = requested_version_id {
        match versions.iter().find(|v| v.id == vid) {
            Some(v) => v.clone(),
            None => {
                // Version not in SPT-filtered list — try all versions (user used "show all")
                match state.forge.get_versions(mod_id, None).await {
                    Ok(all) => match all.into_iter().find(|v| v.id == vid) {
                        Some(v) => v,
                        None => {
                            set_flash(
                                &session,
                                "Selected version not found on Forge",
                                FlashType::Error,
                            );
                            return Ok(HttpResponse::SeeOther()
                                .insert_header(("Location", "/quma/mods"))
                                .finish());
                        }
                    },
                    Err(_) => {
                        set_flash(
                            &session,
                            "Could not verify selected version. Please try again.",
                            FlashType::Error,
                        );
                        return Ok(HttpResponse::SeeOther()
                            .insert_header(("Location", "/quma/mods"))
                            .finish());
                    }
                }
            }
        }
    } else {
        match crate::forge::models::latest_version(&versions) {
            Some(v) => v.clone(),
            None => {
                set_flash(
                    &session,
                    "No compatible version found for current SPT version",
                    FlashType::Error,
                );
                return Ok(HttpResponse::SeeOther()
                    .insert_header(("Location", "/quma/mods"))
                    .finish());
            }
        }
    };

    let mod_info = match state.forge.get_mod(mod_id, false).await {
        Ok(m) => m,
        Err(e) => {
            tracing::warn!(mod_id, err = %e, "failed to fetch mod info");
            set_flash(
                &session,
                "Could not fetch mod info from Forge. Please try again.",
                FlashType::Error,
            );
            return Ok(HttpResponse::SeeOther()
                .insert_header(("Location", "/quma/mods"))
                .finish());
        }
    };

    // Check Fika compatibility if Fika is installed
    {
        let db = state.db.clone();
        let fika_installed = web::block(move || {
            let db = db.lock();
            Ok::<_, anyhow::Error>(db.get_mod_by_forge_id(FIKA_CLIENT_FORGE_ID)?.is_some())
        })
        .await
        .map_err(WebError::from)?
        .map_err(WebError::from)?;

        if fika_installed {
            use crate::forge::models::FikaCompat;
            match &version.fika_compatibility {
                Some(FikaCompat::Incompatible) => {
                    set_flash(
                        &session,
                        &format!(
                            "Warning: {} v{} is marked as Fika INCOMPATIBLE. It may cause issues with multiplayer.",
                            mod_info.name, version.version
                        ),
                        FlashType::Warning,
                    );
                }
                Some(FikaCompat::Unknown) => {
                    set_flash(
                        &session,
                        &format!(
                            "Note: Fika compatibility for {} v{} is unknown.",
                            mod_info.name, version.version
                        ),
                        FlashType::Warning,
                    );
                }
                _ => {}
            }
        }
    }

    // Check if mod is already installed
    {
        let db = state.db.clone();
        let already_installed = web::block(move || {
            let db = db.lock();
            db.get_mod_by_forge_id(mod_id)
        })
        .await
        .map_err(WebError::from)?
        .map_err(WebError::from)?;

        if already_installed.is_some() {
            set_flash(
                &session,
                "This mod is already installed",
                FlashType::Warning,
            );
            return Ok(HttpResponse::SeeOther()
                .insert_header(("Location", "/quma/mods"))
                .finish());
        }
    }

    // Check if the operation should be queued (server running + queue enabled)
    if let Some(resp) = try_queue_mod_op(
        &state,
        &session,
        QueueAction::Install,
        mod_id,
        Some(version.id),
        &mod_info.name,
        "/quma/mods#queue",
    )
    .await?
    {
        return Ok(resp);
    }

    let task_id = match state
        .tasks
        .start_if_not_running("Installing", &mod_info.name, mod_id)
    {
        Some(id) => id,
        None => {
            set_flash(
                &session,
                "This mod is already being installed",
                FlashType::Warning,
            );
            return Ok(HttpResponse::SeeOther()
                .insert_header(("Location", "/quma/mods"))
                .finish());
        }
    };
    let tasks = state.tasks.clone();
    let forge = state.forge.clone();
    let dirs = Arc::clone(&state.dirs);
    let db = state.db.clone();
    let config = state.config_cloned();
    let container_mgr = state.container_mgr.clone();
    let version = version.clone();
    let mod_name = mod_info.name.clone();
    let mod_slug = mod_info.slug.clone();
    let update_cache = state.update_cache.clone();
    let integrity_cache = state.integrity_cache.clone();
    let state_clone = state.clone();

    tokio::spawn(async move {
        let result = async {
            tasks.update_message(
                task_id,
                format!("Resolving dependencies and downloading {mod_name}…"),
            );

            crate::web::install::install_forge_mod_batch(
                &forge,
                &db,
                &dirs,
                &config,
                container_mgr.as_deref(),
                mod_id,
                &mod_name,
                mod_slug.as_deref(),
                &version,
                None,
            )
            .await?;

            // Regenerate convoy catalog if enabled
            state_clone.regenerate_convoy();

            Ok::<_, anyhow::Error>(())
        }
        .await;

        match result {
            Ok(()) => {
                tracing::info!(mod_id, "mod installed successfully");
                update_cache.invalidate();
                integrity_cache.invalidate();
                if mod_id == crate::svm::SVM_FORGE_ID {
                    state_clone.refresh_svm();
                    tracing::info!("SVM installed — config editor reinitialized");
                }
                state_clone.clear_fika_items();
                tasks.complete(task_id, "Mod installed successfully".to_string());
            }
            Err(e) => {
                tracing::error!(mod_id, err = %e, "mod install failed");
                tasks.fail(task_id, format!("Install failed: {e}"));
            }
        }
    });

    Ok(HttpResponse::SeeOther()
        .insert_header(("Location", "/quma/mods"))
        .finish())
}

/// The newer GitHub release for a mod, if there is one.
///
/// `None` covers every "no update to offer" case: not a GitHub release URL,
/// already current, or GitHub unreachable.
async fn github_update(installed: &InstalledMod) -> Option<crate::github::LatestRelease> {
    let r = crate::github::parse_release_url(installed.source_url.as_deref()?)?;
    let rel = crate::github::latest_release_cached(&r).await?;
    (rel.version != crate::github::normalize_version(&installed.version)).then_some(rel)
}

// Caller holds the SVM write lock, shared with overlay transitions.
fn require_unmounted_overlay(state: &AppState) -> Result<(), WebError> {
    if state
        .dirs
        .spt_overlay()
        .is_mounted()
        .map_err(WebError::from)?
    {
        return Err(WebError::BadRequest(
            "Stop the server and unmount its overlay before changing mods".to_string(),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod runtime_update_tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn runtime_update_github_svm_transition_db_order() {
        let root = tempfile::tempdir().unwrap();
        let dirs = crate::dirs::QumaDirs::from_legacy(root.path().into());
        let relative = "SPT/user/mods/TestMod/package.json";
        std::fs::create_dir_all(root.path().join("SPT/user/mods/TestMod")).unwrap();
        std::fs::write(root.path().join("SPT/SPT.Server.exe"), b"").unwrap();
        std::fs::write(root.path().join(relative), b"old").unwrap();
        let db = parking_lot::Mutex::new(crate::db::Database::open_in_memory().unwrap());
        let id = db
            .lock()
            .insert_mod(
                None,
                None,
                "TestMod",
                None,
                "1",
                "url",
                Some("https://github.com/example/repo/releases/download/v1/mod.zip"),
                None,
            )
            .unwrap();
        db.lock()
            .insert_file(id, relative, Some("old-hash"), Some(3))
            .unwrap();
        let archive = tempfile::NamedTempFile::new().unwrap();
        let mut zip = zip::ZipWriter::new(archive.reopen().unwrap());
        zip.start_file(relative, zip::write::SimpleFileOptions::default())
            .unwrap();
        zip.write_all(b"new").unwrap();
        zip.finish().unwrap();
        let prepared = crate::server_transition::test_prepared(&dirs);
        let svm = parking_lot::RwLock::new(None);
        apply_github_archive_under_svm(&prepared, &dirs, &svm, || {
            assert!(crate::server_transition::TransitionGuard::try_acquire(&dirs).is_err());
            assert!(
                svm.try_write().is_none(),
                "GitHub application holds the existing SVM write guard before acquiring DB"
            );
            let db = db.lock();
            crate::ops::update_mod_from_archive(
                &prepared,
                &db,
                &dirs,
                &crate::config::Config::default(),
                id,
                None,
                "2",
                archive.path(),
                Some("https://github.com/example/repo/releases/download/v2/mod.zip"),
            )
        })
        .unwrap();
        assert!(
            svm.try_write().is_some(),
            "refresh callbacks run after the SVM guard is released"
        );
        assert_eq!(std::fs::read(root.path().join(relative)).unwrap(), b"new");
        assert_eq!(db.lock().get_mod(id).unwrap().unwrap().version, "2");
    }
}

async fn prepare_runtime_update(
    state: &AppState,
) -> anyhow::Result<crate::server_transition::PreparedUpdate> {
    let guard = crate::server_transition::acquire(&state.dirs).await?;
    crate::server_transition::prepare_update(
        guard,
        &state.config_cloned(),
        &state.dirs,
        state.container_mgr.as_deref(),
        Some(state.svm.clone()),
    )
    .await
}

fn apply_github_archive_under_svm(
    prepared: &crate::server_transition::PreparedUpdate,
    dirs: &crate::dirs::QumaDirs,
    svm: &parking_lot::RwLock<Option<crate::svm::SvmManager>>,
    apply_archive: impl FnOnce() -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    prepared.validate(dirs)?;
    let _overlay_guard = svm.write();
    apply_archive()
}

/// Update a mod that was installed from a GitHub release.
async fn update_mod_from_github(
    state: &Data<AppState>,
    session: &Session,
    installed: &InstalledMod,
) -> actix_web::Result<HttpResponse> {
    let mod_db_id = installed.id;
    let back = format!("/quma/mods/{mod_db_id}");
    let db_for_claim = state.db.clone();
    let expected_identity = web::block(move || {
        let db = db_for_claim.lock();
        db.read_snapshot(|| {
            let current = db
                .get_mod(mod_db_id)?
                .ok_or(rusqlite::Error::QueryReturnedNoRows)?;
            let files = db.get_files_for_mod(mod_db_id)?;
            Ok(crate::ops::metadata_mod(&current, &files))
        })
        .map_err(anyhow::Error::from)
    })
    .await
    .map_err(WebError::from)?
    .map_err(WebError::from)?;
    let source_spt_version = crate::spt::detect::read_spt_version(&state.dirs.spt_server)
        .map_err(WebError::from)?
        .spt_version;
    let source_layout =
        crate::spt::layout::detect_layout(&state.dirs.spt_server).map_err(WebError::from)?;
    if expected_identity.id != Some(installed.id)
        || expected_identity.forge_id != installed.forge_mod_id
        || expected_identity.version != installed.version
        || expected_identity.source.as_deref() != Some(installed.source.as_str())
        || expected_identity.source_url != installed.source_url
    {
        return Err(WebError::BadRequest(
            "stale GitHub update: installed mod changed before download".into(),
        )
        .into());
    }

    let Some(rel) = github_update(installed).await else {
        set_flash(session, "Already up to date", FlashType::Warning);
        return Ok(HttpResponse::SeeOther()
            .insert_header(("Location", back))
            .finish());
    };

    let tmp_dir = tempfile::tempdir().map_err(WebError::from)?;
    let archive_path = tmp_dir.path().join("mod.zip");
    state
        .forge
        .download_file(&rel.download_url, &archive_path)
        .await
        .map_err(WebError::from)?;

    let dirs = Arc::clone(&state.dirs);
    let config = state.config_cloned();
    let version = rel.version.clone();
    let url = rel.download_url.clone();
    let prepared = prepare_runtime_update(state)
        .await
        .map_err(WebError::from)?;
    let state_guard = state.clone();
    web::block(move || {
        apply_github_archive_under_svm(&prepared, &dirs, &state_guard.svm, || {
            let _archive_owner = tmp_dir;
            let db_owned = open_writer_database(&state_guard, &dirs)?;
            let current = db_owned
                .get_mod(mod_db_id)?
                .ok_or_else(|| anyhow::anyhow!("stale GitHub update: mod was removed"))?;
            let files = db_owned.get_files_for_mod(mod_db_id)?;
            anyhow::ensure!(
                crate::ops::metadata_mod(&current, &files) == expected_identity,
                "stale GitHub update: mod owner or file claims changed during download"
            );
            anyhow::ensure!(
                crate::spt::detect::read_spt_version(&dirs.spt_server)?.spt_version
                    == source_spt_version
                    && crate::spt::layout::detect_layout(&dirs.spt_server)? == source_layout,
                "stale GitHub update: SPT version or runtime layout changed during download"
            );
            crate::ops::update_mod_from_archive(
                &prepared,
                &db_owned,
                &dirs,
                &config,
                mod_db_id,
                None,
                &version,
                &archive_path,
                Some(&url),
            )
        })
        .map_err(WebError::from)
    })
    .await
    .map_err(WebError::from)??;

    state.refresh_svm();
    state.integrity_cache.invalidate();
    set_flash(
        session,
        &format!("Updated {} to {}", installed.name, rel.version),
        FlashType::Success,
    );
    Ok(HttpResponse::SeeOther()
        .insert_header(("Location", back))
        .finish())
}

pub async fn update_mod(
    state: Data<AppState>,
    path: Path<i64>,
    req: HttpRequest,
    session: Session,
    form: Form<crate::web::csrf::CsrfForm>,
) -> actix_web::Result<HttpResponse> {
    let user = require_auth(&req)?;
    require_permission(&user, Permission::ModsUpdate)?;
    if !crate::web::csrf::validate_token(&session, &form.csrf_token) {
        return Err(WebError::Forbidden.into());
    }
    let mod_db_id = path.into_inner();
    let db = state.db.clone();

    let installed = web::block(move || {
        let db = db.lock();
        db.get_mod(mod_db_id)
    })
    .await
    .map_err(WebError::from)?
    .map_err(WebError::from)?
    .ok_or(WebError::NotFound)?;

    let forge_mod_id = match installed.forge_mod_id {
        Some(id) => id,
        None => return update_mod_from_github(&state, &session, &installed).await,
    };

    let versions = state
        .forge
        .get_versions(forge_mod_id, Some(&state.spt_info.spt_version))
        .await
        .map_err(WebError::from)?;

    let version = versions
        .iter()
        .max_by_key(|v| v.id)
        .ok_or(WebError::BadRequest(
            "No compatible update found".to_string(),
        ))?;

    if version.version == installed.version {
        set_flash(&session, "Already up to date", FlashType::Warning);
        return Ok(HttpResponse::SeeOther()
            .insert_header(("Location", format!("/quma/mods/{mod_db_id}")))
            .finish());
    }

    // Check if the operation should be queued
    if let Some(resp) = try_queue_mod_op(
        &state,
        &session,
        QueueAction::Update,
        forge_mod_id,
        Some(version.id),
        &installed.name,
        "/quma/mods#queue",
    )
    .await?
    {
        return Ok(resp);
    }

    let task_id = match state
        .tasks
        .start_if_not_running("Updating", &installed.name, forge_mod_id)
    {
        Some(id) => id,
        None => {
            set_flash(
                &session,
                "This mod is already being updated",
                FlashType::Warning,
            );
            return Ok(HttpResponse::SeeOther()
                .insert_header(("Location", format!("/quma/mods/{mod_db_id}")))
                .finish());
        }
    };
    let tasks = state.tasks.clone();
    let forge = state.forge.clone();
    let dirs = Arc::clone(&state.dirs);
    let db = state.db.clone();
    let config = state.config_cloned();
    let version = version.clone();
    let update_cache = state.update_cache.clone();
    let integrity_cache = state.integrity_cache.clone();
    let state_clone = state.clone();
    let parent_identity = {
        let db = db.lock();
        db.read_snapshot(|| {
            let current = db
                .get_mod(installed.id)?
                .ok_or(rusqlite::Error::QueryReturnedNoRows)?;
            let files = db.get_files_for_mod(installed.id)?;
            Ok(crate::ops::metadata_mod(&current, &files))
        })
        .map_err(anyhow::Error::from)
    };
    let initial_identity = parent_identity
        .as_ref()
        .map_err(|e| WebError::from(anyhow::anyhow!("failed to capture update owner: {e:#}")))?;
    if initial_identity.id != Some(installed.id)
        || initial_identity.forge_id != installed.forge_mod_id
        || initial_identity.version != installed.version
        || initial_identity.source.as_deref() != Some(installed.source.as_str())
        || initial_identity.source_url != installed.source_url
    {
        return Err(WebError::BadRequest(
            "stale update: installed mod changed before download".into(),
        )
        .into());
    }
    let source_spt_version = crate::spt::detect::read_spt_version(&dirs.spt_server)
        .map_err(WebError::from)?
        .spt_version;
    let source_layout =
        crate::spt::layout::detect_layout(&dirs.spt_server).map_err(WebError::from)?;

    tokio::spawn(async move {
        let result = async {
            let parent_identity = parent_identity?;
            tasks.update_message(task_id, "Downloading dependencies…".to_string());
            let dependency_plan = crate::ops::prefetch_web_update_dependencies(
                &forge, &db, &dirs, forge_mod_id, &version,
            ).await?;
            let parent_link = version.link.as_deref()
                .ok_or_else(|| anyhow::anyhow!("version has no download link"));
            let parent_download = async {
                let link = parent_link?;
                let owner = tempfile::tempdir()?;
                let archive_path = owner.path().join("mod.zip");
                forge.download_file(link, &archive_path).await?;
                Ok::<_, anyhow::Error>((owner, archive_path))
            }.await;

            tasks.update_message(task_id, "Preparing update…".to_string());
            let prepared = prepare_runtime_update(&state_clone).await?;
            {
                let db_guard = db.lock();
                let current = db_guard.get_mod(mod_db_id)?
                    .ok_or_else(|| anyhow::anyhow!("stale update: installed mod was removed during download"))?;
                let files = db_guard.get_files_for_mod(mod_db_id)?;
                let current_identity = crate::ops::metadata_mod(&current, &files);
                anyhow::ensure!(current_identity == parent_identity
                    && current.id == installed.id
                    && current.forge_mod_id == Some(forge_mod_id)
                    && current.source == installed.source
                    && current.source_url == installed.source_url
                    && version.id > 0 && !version.version.is_empty(),
                    "stale update: installed mod identity changed during download; retry the update");
                crate::ops::validate_web_update_dependency_state(&db_guard, &dependency_plan)?;
            }
            let current_spt = crate::spt::detect::read_spt_version(&dirs.spt_server)?.spt_version;
            let current_layout = crate::spt::layout::detect_layout(&dirs.spt_server)?;
            anyhow::ensure!(current_spt == source_spt_version
                && current_spt == dependency_plan.spt_version
                && current_layout == source_layout
                && current_layout == dependency_plan.layout,
                "stale update: SPT version or runtime layout changed during download; retry the update");
            let (dep_db_ids, dep_nodes) = crate::ops::apply_prefetched_web_update_dependencies(
                prepared.clone(), dependency_plan, &db, &dirs, &config,
            ).await?;

            let parent_result = async {
                let (tmp_dir, archive_path) = parent_download?;
                tasks.update_message(task_id, "Extracting update…".to_string());

                // Extract to staging on the same filesystem so rename() works.
                // Move both owners into the blocking phase; paths alone do not
                // keep a canceled request's temporary objects alive.
                let staging = crate::ops::owned_staging_tempdir(&dirs)?;
                let layout = crate::spt::layout::detect_layout(&dirs.spt_server)?;
                let (staging, extracted) = actix_web::web::block(move || {
                    let _archive_owner = tmp_dir;
                    let extracted = crate::spt::mods::extract_mod_for_layout(
                        &archive_path,
                        staging.path(),
                        layout,
                    )?;
                    Ok::<_, anyhow::Error>((staging, extracted))
                })
                .await??;

                crate::ops::apply_mod_update_owned_stage(
                    prepared.clone(),
                    db.clone(),
                    dirs.as_ref().clone(),
                    config.clone(),
                    staging,
                    extracted,
                    mod_db_id,
                    version.id,
                    version.version.clone(),
                )
                .await?;

                crate::ops::record_dep_edges_from_tree_prepared(
                    &prepared, &db, &dirs, mod_db_id, &dep_nodes,
                )?;

                // Regenerate convoy catalog if enabled
                state_clone.regenerate_convoy();

                Ok::<_, anyhow::Error>(())
            }
            .await;
            parent_result.map_err(|e| {
                if dep_db_ids.is_empty() {
                    e
                } else {
                    anyhow::anyhow!(
                        "{e:#}; {} dependency installation(s) completed and were retained",
                        dep_db_ids.len()
                    )
                }
            })
        }
        .await;

        match result {
            Ok(()) => {
                state_clone.refresh_svm();
                tracing::info!(mod_db_id, "mod updated successfully");
                update_cache.invalidate();
                integrity_cache.invalidate();
                state_clone.clear_fika_items();
                tasks.complete(task_id, "Mod updated successfully".to_string());
            }
            Err(e) => {
                tracing::error!(mod_db_id, err = %e, "mod update failed");
                tasks.fail(task_id, format!("Update failed: {e}"));
            }
        }
    });

    Ok(HttpResponse::SeeOther()
        .insert_header(("Location", format!("/quma/mods/{mod_db_id}")))
        .finish())
}

pub async fn remove_mod(
    state: Data<AppState>,
    path: Path<i64>,
    req: HttpRequest,
    session: Session,
    form: Form<crate::web::csrf::CsrfForm>,
) -> actix_web::Result<HttpResponse> {
    let user = require_auth(&req)?;
    require_permission(&user, Permission::ModsRemove)?;
    if !crate::web::csrf::validate_token(&session, &form.csrf_token) {
        return Err(WebError::Forbidden.into());
    }
    let mod_db_id = path.into_inner();

    // Look up the installed mod for queue metadata
    let db = state.db.clone();
    let installed = web::block(move || {
        let db = db.lock();
        db.get_mod(mod_db_id)
    })
    .await
    .map_err(WebError::from)?
    .map_err(WebError::from)?
    .ok_or(WebError::NotFound)?;

    // Check if the operation should be queued (only for forge mods)
    if let Some(forge_mod_id) = installed.forge_mod_id {
        if let Some(resp) = try_queue_mod_op(
            &state,
            &session,
            QueueAction::Remove,
            forge_mod_id,
            None,
            &installed.name,
            "/quma/mods#queue",
        )
        .await?
        {
            return Ok(resp);
        }
    }

    let dirs = Arc::clone(&state.dirs);
    let config = state.config_cloned();

    let transition = crate::server_transition::acquire(&dirs)
        .await
        .map_err(WebError::from)?;
    let prepared = crate::server_transition::prepare_update(
        transition,
        &config,
        &dirs,
        state.container_mgr.as_deref(),
        Some(state.svm.clone()),
    )
    .await
    .map_err(WebError::from)?;
    let state_guard = state.clone();
    tracing::info!(mod_db_id, mod_name = %installed.name, "removing mod");
    web::block(move || {
        prepared.validate(&dirs).map_err(WebError::from)?;
        let _overlay_guard = state_guard.svm.write();
        require_unmounted_overlay(&state_guard)?;
        let db_owned = open_writer_database(&state_guard, &dirs).map_err(WebError::from)?;
        crate::ops::remove_mod_by_id(&prepared, &db_owned, &dirs, &config, mod_db_id)
            .map_err(WebError::from)
    })
    .await
    .map_err(WebError::from)??;

    state.update_cache.invalidate();
    state.integrity_cache.invalidate();
    state.regenerate_convoy();
    state.clear_fika_items();
    state.refresh_svm();
    set_flash(&session, "Mod removed", FlashType::Success);
    Ok(HttpResponse::SeeOther()
        .insert_header(("Location", "/quma/mods"))
        .finish())
}

pub async fn toggle_disable(
    state: Data<AppState>,
    path: Path<i64>,
    req: HttpRequest,
    session: Session,
    form: Form<crate::web::csrf::CsrfForm>,
) -> actix_web::Result<HttpResponse> {
    let user = require_auth(&req)?;
    require_permission(&user, Permission::ModsDisable)?;
    if !crate::web::csrf::validate_token(&session, &form.csrf_token) {
        return Err(WebError::Forbidden.into());
    }
    let mod_db_id = path.into_inner();

    let db = state.db.clone();
    let installed = web::block(move || {
        let db = db.lock();
        db.get_mod(mod_db_id)
    })
    .await
    .map_err(WebError::from)?
    .map_err(WebError::from)?
    .ok_or(WebError::NotFound)?;

    let dirs = Arc::clone(&state.dirs);
    let config = state.config_cloned();
    let was_disabled = installed.disabled;
    let mod_name = installed.name.clone();
    let state_guard = state.clone();
    let transition = crate::server_transition::acquire(&dirs)
        .await
        .map_err(WebError::from)?;
    let prepared = crate::server_transition::prepare_update(
        transition,
        &config,
        &dirs,
        state.container_mgr.as_deref(),
        Some(state.svm.clone()),
    )
    .await
    .map_err(WebError::from)?;

    web::block(move || {
        prepared.validate(&dirs).map_err(WebError::from)?;
        let _overlay_guard = state_guard.svm.write();
        require_unmounted_overlay(&state_guard)?;
        let db_owned = open_writer_database(&state_guard, &dirs).map_err(WebError::from)?;
        if was_disabled {
            crate::ops::enable_mod_under_transition(&prepared, &db_owned, &dirs, &config, mod_db_id)
        } else {
            crate::ops::disable_mod_under_transition(
                &prepared, &db_owned, &dirs, &config, mod_db_id,
            )
        }
        .map_err(WebError::from)
    })
    .await
    .map_err(WebError::from)??;

    state.integrity_cache.invalidate();
    state.regenerate_convoy();
    state.clear_fika_items();

    if was_disabled {
        set_flash(
            &session,
            &format!("{mod_name} has been enabled"),
            FlashType::Success,
        );
    } else {
        set_flash(
            &session,
            &format!("{mod_name} has been disabled"),
            FlashType::Success,
        );
    }
    Ok(HttpResponse::SeeOther()
        .insert_header(("Location", format!("/quma/mods/{mod_db_id}")))
        .finish())
}

pub async fn update_all_mods(
    state: Data<AppState>,
    req: HttpRequest,
    session: Session,
    form: Form<crate::web::csrf::CsrfForm>,
) -> actix_web::Result<HttpResponse> {
    let user = require_auth(&req)?;
    require_permission(&user, Permission::ModsUpdate)?;
    if !crate::web::csrf::validate_token(&session, &form.csrf_token) {
        return Err(WebError::Forbidden.into());
    }
    let installed = list_installed_mods(state.db.clone()).await?;
    let initial_claims = {
        let db = state.db.clone();
        web::block(move || {
            let db = db.lock();
            db.read_snapshot(|| {
                let mut claims = std::collections::HashMap::new();
                for owner in db.list_mods()? {
                    let files = db.get_files_for_mod(owner.id)?;
                    claims.insert(owner.id, crate::ops::metadata_mod(&owner, &files));
                }
                Ok(claims)
            })
            .map_err(anyhow::Error::from)
        })
        .await
        .map_err(WebError::from)?
        .map_err(WebError::from)?
    };
    let initial_spt_version = crate::spt::detect::read_spt_version(&state.dirs.spt_server)
        .map_err(WebError::from)?
        .spt_version;
    let initial_layout =
        crate::spt::layout::detect_layout(&state.dirs.spt_server).map_err(WebError::from)?;
    let installed: Vec<InstalledMod> = if state.config_cloned().update_disabled_mods {
        installed
    } else {
        installed.into_iter().filter(|m| !m.disabled).collect()
    };

    if installed.is_empty() {
        return Ok(HttpResponse::SeeOther()
            .insert_header(("Location", "/quma/mods"))
            .finish());
    }

    let check_list: Vec<(i64, String)> = installed
        .iter()
        .filter_map(|m| m.forge_mod_id.map(|id| (id, m.version.clone())))
        .collect();

    let results = state
        .forge
        .check_updates(&check_list, &state.spt_info.spt_version)
        .await
        .map_err(WebError::from)?;

    // Check if operations should be queued (server running + queue enabled)
    if should_queue_operation(&state).await {
        let task_id = match state.tasks.start_if_no_active(
            "Queueing updates",
            &format!("{} updates", results.updates.len()),
            0,
        ) {
            Some(id) => id,
            None => {
                set_flash(
                    &session,
                    "Please wait for current operations",
                    FlashType::Warning,
                );
                return Ok(HttpResponse::SeeOther()
                    .insert_header(("Location", "/quma/mods"))
                    .finish());
            }
        };
        let tasks = state.tasks.clone();
        let state_clone = state.clone();
        let updates = results.updates.clone();

        tokio::spawn(async move {
            let total = updates.len();
            let mut queued = 0;
            for (i, update) in updates.iter().enumerate() {
                tasks.update_message(
                    task_id,
                    format!(
                        "Downloading {}/{}: {}",
                        i + 1,
                        total,
                        update.current_version.name
                    ),
                );
                match crate::queue::stage_and_queue_update(
                    &state_clone.forge,
                    &state_clone.db,
                    &state_clone.dirs,
                    update.current_version.mod_id,
                    update.recommended_version.id,
                    &update.current_version.name,
                    None,
                )
                .await
                {
                    Ok(_) => queued += 1,
                    Err(e) => {
                        tracing::error!(
                            mod_name = %update.current_version.name,
                            err = %e,
                            "failed to queue update"
                        );
                    }
                }
            }
            tasks.complete(task_id, format!("{queued} update(s) queued"));
        });

        set_flash(
            &session,
            "Downloading and queueing updates...",
            FlashType::Success,
        );
        return Ok(HttpResponse::SeeOther()
            .insert_header(("Location", "/quma/mods#queue"))
            .finish());
    }

    let task_id = match state.tasks.start_if_no_active("Updating", "all mods", 0) {
        Some(id) => id,
        None => {
            set_flash(
                &session,
                "Please wait for current operations to finish before updating all",
                FlashType::Warning,
            );
            return Ok(HttpResponse::SeeOther()
                .insert_header(("Location", "/quma/mods"))
                .finish());
        }
    };
    let tasks = state.tasks.clone();
    let forge = state.forge.clone();
    let dirs = Arc::clone(&state.dirs);
    let db = state.db.clone();
    let config = state.config_cloned();
    let installed = installed.clone();
    let initial_claims = Arc::new(initial_claims);
    let update_cache = state.update_cache.clone();
    let integrity_cache = state.integrity_cache.clone();
    let state_clone = state.clone();

    tokio::spawn(async move {
        let total = results.updates.len();
        let mut success_count = 0;

        for (i, update) in results.updates.iter().enumerate() {
            tasks.update_message(task_id, format!("Updating mod {} of {}...", i + 1, total));

            let link = match &update.recommended_version.link {
                Some(l) => l.clone(),
                None => continue,
            };

            let mod_db = match installed
                .iter()
                .find(|m| m.forge_mod_id == Some(update.current_version.mod_id))
            {
                Some(m) => m,
                None => continue,
            };
            let mod_db_id = mod_db.id;
            let Some(expected_owner) = initial_claims.get(&mod_db_id) else {
                tracing::error!(mod_db_id, "missing pre-download update claim");
                continue;
            };
            if expected_owner.forge_id != mod_db.forge_mod_id
                || expected_owner.version != mod_db.version
                || expected_owner.name != mod_db.name
                || expected_owner.slug != mod_db.slug
                || expected_owner.guid != mod_db.guid
                || expected_owner.disabled != mod_db.disabled
                || expected_owner.group_id != mod_db.group_id
                || expected_owner.source.as_deref() != Some(mod_db.source.as_str())
                || expected_owner.source_url != mod_db.source_url
            {
                tracing::error!(
                    mod_db_id,
                    "stale update: update result no longer matches installed owner"
                );
                continue;
            }

            let result = async {
                tasks.update_message(
                    task_id,
                    format!("Downloading {} ({}/{})…", mod_db.name, i + 1, total),
                );

                let tmp_dir = tempfile::tempdir()?;
                let archive_path = tmp_dir.path().join("mod.zip");
                forge.download_file(&link, &archive_path).await?;

                tasks.update_message(
                    task_id,
                    format!("Extracting {} ({}/{})…", mod_db.name, i + 1, total),
                );

                let staging = crate::ops::owned_staging_tempdir(&dirs)?;
                let layout = crate::spt::layout::detect_layout(&dirs.spt_server)?;
                let (staging, extracted) = actix_web::web::block(move || {
                    let _archive_owner = tmp_dir;
                    let extracted = crate::spt::mods::extract_mod_for_layout(
                        &archive_path,
                        staging.path(),
                        layout,
                    )?;
                    Ok::<_, anyhow::Error>((staging, extracted))
                })
                .await??;

                let prepared = prepare_runtime_update(&state_clone).await?;
                let db_check = db.clone();
                let expected = initial_claims
                    .get(&mod_db_id)
                    .cloned()
                    .ok_or_else(|| anyhow::anyhow!("missing pre-download owner claim"))?;
                actix_web::web::block(move || {
                    let db = db_check.lock();
                    let current = db.get_mod(mod_db_id)?.ok_or_else(|| {
                        anyhow::anyhow!("stale update: mod was removed during download")
                    })?;
                    let files = db.get_files_for_mod(mod_db_id)?;
                    anyhow::ensure!(
                        crate::ops::metadata_mod(&current, &files) == expected,
                        "stale update: mod owner or file claims changed during download"
                    );
                    Ok::<_, anyhow::Error>(())
                })
                .await??;
                let current_spt =
                    crate::spt::detect::read_spt_version(&dirs.spt_server)?.spt_version;
                let current_layout = crate::spt::layout::detect_layout(&dirs.spt_server)?;
                anyhow::ensure!(
                    current_spt == initial_spt_version && current_layout == initial_layout,
                    "stale update: SPT version or runtime layout changed during download"
                );
                crate::ops::apply_mod_update_owned_stage(
                    prepared,
                    db.clone(),
                    dirs.as_ref().clone(),
                    config.clone(),
                    staging,
                    extracted,
                    mod_db_id,
                    update.recommended_version.id,
                    update.recommended_version.version.clone(),
                )
                .await?;
                Ok::<_, anyhow::Error>(())
            }
            .await;

            match result {
                Ok(()) => {
                    // Refresh before the next download yields: the SVM editor must
                    // never retain the pre-update preset during a long bulk update.
                    state_clone.refresh_svm();
                    success_count += 1;
                }
                Err(e) => tracing::error!(mod_db_id, err = %e, "update failed during update-all"),
            }
        }
        // Regenerate convoy catalog after all updates
        state_clone.regenerate_convoy();

        update_cache.invalidate();
        integrity_cache.invalidate();

        if success_count == total {
            state_clone.clear_fika_items();
            tasks.complete(task_id, format!("All {total} mods updated successfully"));
        } else if success_count > 0 {
            state_clone.clear_fika_items();
            tasks.complete(
                task_id,
                format!("{success_count}/{total} mods updated (some failed — check logs)"),
            );
        } else {
            tasks.fail(task_id, format!("All {total} updates failed"));
        }
    });

    Ok(HttpResponse::SeeOther()
        .insert_header(("Location", "/quma/mods"))
        .finish())
}

pub async fn list_body_partial(
    state: Data<AppState>,
    req: HttpRequest,
    session: Session,
    query: Query<ModListQuery>,
) -> actix_web::Result<Html> {
    let user = require_auth(&req)?;
    let csrf_token = crate::web::csrf::get_or_create_token(&session);
    let filter = parse_mod_list_query(&query);
    let sc = sort_column_str(filter.sort_column).to_string();
    let sd = sort_dir_str(filter.sort_dir).to_string();
    let db = state.db.clone();

    let (filtered_entries, addon_counts, all_files, excluded_mods) = web::block(move || {
        let db = db.lock();
        let filtered = db.list_mods_filtered(&filter)?;
        let addon_counts = db.count_addons_by_mod()?;
        let files = db.get_all_tracked_files()?;
        let mods = db.list_mods_with_file_counts()?;
        // build set of mod IDs excluded from headless
        let excluded: std::collections::HashSet<i64> = mods
            .iter()
            .filter(|(m, _, _)| crate::ops::is_excluded_from_headless(&db, m.id))
            .filter_map(|(m, _, _)| m.forge_mod_id)
            .collect();
        Ok::<_, anyhow::Error>((filtered, addon_counts, files, excluded))
    })
    .await
    .map_err(WebError::from)?
    .map_err(WebError::from)?;

    let client_file_mods: std::collections::HashSet<i64> = all_files
        .into_iter()
        .filter(|f| crate::ops::is_client_file(&f.file_path))
        .filter_map(|f| f.mod_id)
        .collect();

    let mods: Vec<ModListEntry> = filtered_entries
        .into_iter()
        .map(|row| ModListEntry::from_db_row(row, &addon_counts, &client_file_mods, &excluded_mods))
        .filter(|e| !e.mod_info.forge_mod_id.is_some_and(is_infrastructure_mod))
        .collect();

    let grand_total_size: i64 = mods.iter().map(|m| m.total_size).sum();

    let tmpl = ListBodyTemplate {
        user,
        mods,
        grand_total_size,
        csrf_token,
        sort_column: sc,
        sort_dir: sd,
    };
    Ok(Html::new(tmpl.render().map_err(WebError::from)?))
}

#[derive(Template)]
#[template(path = "partials/status_integrity.html")]
struct IntegrityTemplate {
    report: IntegrityHealth,
    csrf_token: String,
}

pub async fn integrity_partial(
    state: Data<AppState>,
    req: HttpRequest,
    session: Session,
) -> actix_web::Result<Html> {
    require_auth(&req)?;
    let csrf_token = crate::web::csrf::get_or_create_token(&session);

    if state.integrity_cache.is_stale() {
        state.integrity_cache.start_check(
            state.db.clone(),
            state.dirs.as_ref().clone(),
            state.events.clone(),
        );
    }

    match state.integrity_cache.get() {
        Some(report) => {
            let tmpl = IntegrityTemplate { report, csrf_token };
            Ok(Html::new(tmpl.render().map_err(WebError::from)?))
        }
        None => {
            Ok(Html::new(
                r#"<div class="card"><h2>Integrity</h2><p class="text-muted loading-pulse">Checking...</p></div>"#.to_string()
            ))
        }
    }
}

#[derive(Template)]
#[template(path = "files.html")]
struct FileTrackingTemplate {
    user: SessionUser,
    nav: NavContext,
    flash: Option<FlashMessage>,
    csrf_token: String,
    report: IntegrityHealth,
}

pub async fn file_tracking_page(
    state: Data<AppState>,
    req: HttpRequest,
    session: Session,
) -> actix_web::Result<Html> {
    let user = require_auth(&req)?;
    require_permission(&user, Permission::ModsInstall)?;
    let flash = take_flash(&session);
    let csrf_token = crate::web::csrf::get_or_create_token(&session);

    if state.integrity_cache.is_stale() {
        state.integrity_cache.start_check(
            state.db.clone(),
            state.dirs.as_ref().clone(),
            state.events.clone(),
        );
    }

    let report = state.integrity_cache.get().unwrap_or(IntegrityHealth {
        tracked_files: 0,
        missing_files: vec![],
        modified_files: vec![],
        unverified_files: vec![],
        untracked_dirs: vec![],
    });

    let tmpl = FileTrackingTemplate {
        user,
        nav: NavContext::from_state(&state),
        flash,
        csrf_token,
        report,
    };
    Ok(Html::new(tmpl.render().map_err(WebError::from)?))
}

pub async fn integrity_recheck(
    state: Data<AppState>,
    req: HttpRequest,
    session: Session,
    form: Form<crate::web::csrf::CsrfForm>,
) -> actix_web::Result<HttpResponse> {
    let user = require_auth(&req)?;
    require_permission(&user, Permission::ModsInstall)?;
    if !crate::web::csrf::validate_token(&session, &form.csrf_token) {
        return Err(WebError::Forbidden.into());
    }
    state.integrity_cache.invalidate();
    state.integrity_cache.start_check(
        state.db.clone(),
        state.dirs.as_ref().clone(),
        state.events.clone(),
    );
    Ok(HttpResponse::NoContent().finish())
}

#[derive(Template)]
#[template(path = "partials/integrity_progress.html")]
struct IntegrityProgressTemplate {
    checked: usize,
    total: usize,
    running: bool,
}

pub async fn integrity_progress(
    state: Data<AppState>,
    req: HttpRequest,
) -> actix_web::Result<Html> {
    require_auth(&req)?;
    let (checked, total) = state.integrity_cache.progress();
    let running = state.integrity_cache.is_running();
    let tmpl = IntegrityProgressTemplate {
        checked,
        total,
        running,
    };
    Ok(Html::new(tmpl.render().map_err(WebError::from)?))
}

// ── Addon Handlers ────────────────────────────────────────────────────

#[derive(Template)]
#[template(path = "mods/partials/addon_list.html")]
struct AddonListTemplate {
    addons: Vec<InstalledAddon>,
    csrf_token: String,
    can_disable: bool,
    can_remove: bool,
}

pub async fn list_addons_partial(
    state: Data<AppState>,
    req: HttpRequest,
    session: Session,
    path: Path<i64>,
) -> actix_web::Result<Html> {
    let user = require_auth(&req)?;
    let csrf_token = crate::web::csrf::get_or_create_token(&session);
    let mod_db_id = path.into_inner();
    let db = state.db.clone();

    let addons = web::block(move || {
        let db = db.lock();
        db.list_addons_for_mod(mod_db_id)
    })
    .await
    .map_err(WebError::from)?
    .map_err(WebError::from)?;

    let can_disable = user.can("mods.disable");
    let can_remove = user.can("mods.remove");

    let tmpl = AddonListTemplate {
        addons,
        csrf_token,
        can_disable,
        can_remove,
    };
    Ok(Html::new(tmpl.render().map_err(WebError::from)?))
}

#[derive(serde::Deserialize)]
pub struct AddonSearchQuery {
    pub q: Option<String>,
    pub parent: i64,
}

#[derive(Template)]
#[template(path = "mods/partials/addon_search_results.html")]
struct AddonSearchResultsTemplate {
    results: Vec<AddonSearchResult>,
    parent_mod_db_id: i64,
    csrf_token: String,
    error: Option<String>,
}

pub struct AddonSearchResult {
    pub id: i64,
    pub name: String,
    pub description: Option<String>,
    #[allow(dead_code)]
    pub mod_id: i64,
}

pub async fn search_addons(
    state: Data<AppState>,
    req: HttpRequest,
    session: Session,
    query: Query<AddonSearchQuery>,
) -> actix_web::Result<Html> {
    let user = require_auth(&req)?;
    require_permission(&user, Permission::ModsInstall)?;
    let csrf_token = crate::web::csrf::get_or_create_token(&session);
    let parent_mod_db_id = query.parent;

    let search_query = query.q.as_deref().unwrap_or("").trim();
    if search_query.is_empty() {
        let tmpl = AddonSearchResultsTemplate {
            results: vec![],
            parent_mod_db_id,
            csrf_token,
            error: None,
        };
        return Ok(Html::new(tmpl.render().map_err(WebError::from)?));
    }

    // Get the parent mod to find its forge_mod_id
    let db = state.db.clone();
    let parent_mod = web::block(move || {
        let db = db.lock();
        db.get_mod(parent_mod_db_id)
    })
    .await
    .map_err(WebError::from)?
    .map_err(WebError::from)?;

    let parent_forge_mod_id = match parent_mod.and_then(|m| m.forge_mod_id) {
        Some(id) => id,
        None => {
            let tmpl = AddonSearchResultsTemplate {
                results: vec![],
                parent_mod_db_id,
                csrf_token,
                error: Some("Parent mod not found".to_string()),
            };
            return Ok(Html::new(tmpl.render().map_err(WebError::from)?));
        }
    };

    let results = match state.forge.search_addons(search_query).await {
        Ok(forge_results) => forge_results
            .into_iter()
            .filter(|a| a.mod_id == Some(parent_forge_mod_id))
            .map(|a| AddonSearchResult {
                id: a.id,
                name: a.name,
                description: a.description,
                mod_id: a.mod_id.unwrap_or(0),
            })
            .collect(),
        Err(e) => {
            tracing::warn!(err = %e, "failed to search addons");
            let tmpl = AddonSearchResultsTemplate {
                results: vec![],
                parent_mod_db_id,
                csrf_token,
                error: Some("Search failed. Please try again.".to_string()),
            };
            return Ok(Html::new(tmpl.render().map_err(WebError::from)?));
        }
    };

    let tmpl = AddonSearchResultsTemplate {
        results,
        parent_mod_db_id,
        csrf_token,
        error: None,
    };
    Ok(Html::new(tmpl.render().map_err(WebError::from)?))
}

#[derive(serde::Deserialize)]
pub struct InstallAddonForm {
    addon_id: i64,
    csrf_token: String,
}

pub async fn install_addon(
    form: Form<InstallAddonForm>,
    state: Data<AppState>,
    req: HttpRequest,
    session: Session,
    path: Path<i64>,
) -> actix_web::Result<HttpResponse> {
    let user = require_auth(&req)?;
    require_permission(&user, Permission::ModsInstall)?;
    if !crate::web::csrf::validate_token(&session, &form.csrf_token) {
        return Err(WebError::Forbidden.into());
    }

    let parent_mod_db_id = path.into_inner();
    let addon_forge_id = form.addon_id;

    // Get parent mod
    let db = state.db.clone();
    let parent_mod = web::block(move || {
        let db = db.lock();
        db.get_mod(parent_mod_db_id)
    })
    .await
    .map_err(WebError::from)?
    .map_err(WebError::from)?;

    let parent_mod = match parent_mod {
        Some(m) => m,
        None => {
            set_flash(&session, "Parent mod not found", FlashType::Error);
            return Ok(HttpResponse::SeeOther()
                .insert_header(("Location", "/quma/mods"))
                .finish());
        }
    };

    // Check if already installed
    {
        let db = state.db.clone();
        let already_installed = web::block(move || {
            let db = db.lock();
            db.get_addon_by_forge_id(addon_forge_id)
        })
        .await
        .map_err(WebError::from)?
        .map_err(WebError::from)?;

        if already_installed.is_some() {
            set_flash(
                &session,
                "This addon is already installed",
                FlashType::Warning,
            );
            return Ok(HttpResponse::SeeOther()
                .insert_header(("Location", format!("/quma/mods/{}", parent_mod_db_id)))
                .finish());
        }
    }

    // Fetch addon info from Forge
    let addon_info = match state.forge.get_addon(addon_forge_id, false).await {
        Ok(a) => a,
        Err(e) => {
            tracing::warn!(addon_id = addon_forge_id, err = %e, "failed to fetch addon info");
            set_flash(
                &session,
                "Could not fetch addon info from Forge. Please try again.",
                FlashType::Error,
            );
            return Ok(HttpResponse::SeeOther()
                .insert_header(("Location", format!("/quma/mods/{}", parent_mod_db_id)))
                .finish());
        }
    };

    // Fetch versions
    let versions = match state.forge.get_addon_versions(addon_forge_id).await {
        Ok(v) => v,
        Err(e) => {
            tracing::warn!(addon_id = addon_forge_id, err = %e, "failed to fetch addon versions");
            set_flash(
                &session,
                "Could not fetch addon versions. Please try again.",
                FlashType::Error,
            );
            return Ok(HttpResponse::SeeOther()
                .insert_header(("Location", format!("/quma/mods/{}", parent_mod_db_id)))
                .finish());
        }
    };

    let version = match versions.iter().max_by_key(|v| v.id) {
        Some(v) => v,
        None => {
            set_flash(
                &session,
                "No versions available for this addon",
                FlashType::Error,
            );
            return Ok(HttpResponse::SeeOther()
                .insert_header(("Location", format!("/quma/mods/{}", parent_mod_db_id)))
                .finish());
        }
    };

    // Check if the operation should be queued
    let parent_forge_mod_id = match parent_mod.forge_mod_id {
        Some(id) => id,
        None => {
            set_flash(
                &session,
                "Cannot queue addon for a mod installed from URL/file (no Forge ID)",
                FlashType::Error,
            );
            return Ok(HttpResponse::SeeOther()
                .insert_header(("Location", format!("/quma/mods/{}", parent_mod_db_id)))
                .finish());
        }
    };
    if let Some(resp) = try_queue_addon_op(
        &state,
        &session,
        &user,
        QueueAction::Install,
        addon_forge_id,
        Some(version.id),
        &addon_info.name,
        parent_forge_mod_id,
        &format!("/quma/mods/{}#queue", parent_mod_db_id),
    )
    .await?
    {
        return Ok(resp);
    }

    // Install immediately
    let task_id =
        match state
            .tasks
            .start_if_not_running("Installing addon", &addon_info.name, addon_forge_id)
        {
            Some(id) => id,
            None => {
                set_flash(
                    &session,
                    "This addon is already being installed",
                    FlashType::Warning,
                );
                return Ok(HttpResponse::SeeOther()
                    .insert_header(("Location", format!("/quma/mods/{}", parent_mod_db_id)))
                    .finish());
            }
        };

    let tasks = state.tasks.clone();
    let forge = state.forge.clone();
    let dirs = Arc::clone(&state.dirs);
    let config = state.config_cloned();
    let version = version.clone();
    let addon_name = addon_info.name.clone();
    let addon_slug = addon_info.slug.clone();
    let integrity_cache = state.integrity_cache.clone();
    let state_clone = state.clone();

    tokio::spawn(async move {
        let result = async {
            tasks.update_message(task_id, format!("Downloading {addon_name}…"));

            let link = version
                .link
                .as_deref()
                .ok_or_else(|| anyhow::anyhow!("version has no download link"))?;
            let tmp_dir = tempfile::tempdir()?;
            let archive_path = tmp_dir.path().join("addon.zip");
            forge.download_file(link, &archive_path).await?;

            tasks.update_message(task_id, format!("Extracting {addon_name}…"));

            let prepared = prepare_runtime_update(&state_clone).await?;
            let worker_state = state_clone.clone();
            web::block(move || {
                let _archive_owner = tmp_dir;
                let db_owned = open_writer_database(&worker_state, &dirs)?;
                let req = crate::ops::InstallAddonRequest {
                    db: &db_owned,
                    dirs: &dirs,
                    config: &config,
                    forge_addon_id: Some(addon_forge_id),
                    parent_mod_id: parent_mod_db_id,
                    version_id: Some(version.id),
                    name: &addon_name,
                    slug: addon_slug.as_deref(),
                    version: &version.version,
                    mod_version_constraint: version.mod_version_constraint.as_deref(),
                    archive_path: &archive_path,
                    source: crate::ops::ModSource::Forge,
                    source_url: None,
                };

                crate::ops::install_addon_from_archive_prepared(&prepared, &req)
            })
            .await??;
            Ok::<_, anyhow::Error>(())
        }
        .await;

        match result {
            Ok(_) => {
                state_clone.clear_fika_items();
                tasks.complete(task_id, "Addon installed successfully".to_string());
                integrity_cache.invalidate();
                state_clone.regenerate_convoy();
            }
            Err(e) => {
                tracing::error!(task_id, err = %e, "addon install failed");
                tasks.fail(task_id, format!("Install failed: {e}"));
            }
        }
    });

    set_flash(&session, "Addon installation started", FlashType::Success);
    Ok(HttpResponse::SeeOther()
        .insert_header(("Location", format!("/quma/mods/{}", parent_mod_db_id)))
        .finish())
}

#[derive(serde::Deserialize)]
pub struct AddonActionForm {
    csrf_token: String,
}

pub async fn update_addon(
    form: Form<AddonActionForm>,
    state: Data<AppState>,
    req: HttpRequest,
    session: Session,
    path: Path<i64>,
) -> actix_web::Result<HttpResponse> {
    let user = require_auth(&req)?;
    require_permission(&user, Permission::ModsUpdate)?;
    if !crate::web::csrf::validate_token(&session, &form.csrf_token) {
        return Err(WebError::Forbidden.into());
    }

    let addon_db_id = path.into_inner();

    // Get addon info
    let db = state.db.clone();
    let addon = web::block(move || {
        let db = db.lock();
        db.get_addon(addon_db_id)
    })
    .await
    .map_err(WebError::from)?
    .map_err(WebError::from)?;

    let addon = match addon {
        Some(a) => a,
        None => {
            set_flash(&session, "Addon not found", FlashType::Error);
            return Ok(HttpResponse::SeeOther()
                .insert_header(("Location", "/quma/mods"))
                .finish());
        }
    };

    let claim_db = state.db.clone();
    let (addon_identity, parent_identity) = web::block(move || {
        let db = claim_db.lock();
        db.read_snapshot(|| {
            let current_addon = db
                .get_addon(addon_db_id)?
                .ok_or(rusqlite::Error::QueryReturnedNoRows)?;
            let addon_files = db.get_files_for_addon(addon_db_id)?;
            let parent = db
                .get_mod(current_addon.parent_mod_id)?
                .ok_or(rusqlite::Error::QueryReturnedNoRows)?;
            let parent_files = db.get_files_for_mod(parent.id)?;
            Ok((
                crate::ops::metadata_addon(&current_addon, &addon_files),
                crate::ops::metadata_mod(&parent, &parent_files),
            ))
        })
        .map_err(anyhow::Error::from)
    })
    .await
    .map_err(WebError::from)?
    .map_err(WebError::from)?;
    let source_spt_version = crate::spt::detect::read_spt_version(&state.dirs.spt_server)
        .map_err(WebError::from)?
        .spt_version;
    let source_layout =
        crate::spt::layout::detect_layout(&state.dirs.spt_server).map_err(WebError::from)?;
    if addon_identity.id != Some(addon.id)
        || addon_identity.forge_id != Some(addon.forge_addon_id)
        || addon_identity.version != addon.version
        || addon_identity.parent_mod_id != Some(addon.parent_mod_id)
        || addon_identity.mod_version_constraint != addon.mod_version_constraint
    {
        return Err(WebError::BadRequest(
            "stale addon update: owner changed before version lookup".into(),
        )
        .into());
    }

    // Look up parent mod's forge_mod_id for staging
    let parent_mod_db_id = addon.parent_mod_id;
    let parent_forge_mod_id_opt = {
        let db = state.db.lock();
        db.get_mod(parent_mod_db_id)
            .ok()
            .flatten()
            .and_then(|m| m.forge_mod_id)
    };
    let parent_forge_mod_id = match parent_forge_mod_id_opt {
        Some(id) => id,
        None => {
            set_flash(
                &session,
                "Cannot queue addon update for a mod installed from URL/file (no Forge ID)",
                FlashType::Error,
            );
            return Ok(HttpResponse::SeeOther()
                .insert_header(("Location", format!("/quma/mods/{}", addon.parent_mod_id)))
                .finish());
        }
    };
    if parent_identity.forge_id != Some(parent_forge_mod_id) {
        return Err(WebError::BadRequest(
            "stale addon update: parent identity changed before version lookup".into(),
        )
        .into());
    }

    // Fetch latest version
    let versions = match state.forge.get_addon_versions(addon.forge_addon_id).await {
        Ok(v) => v,
        Err(e) => {
            tracing::warn!(forge_id = addon.forge_addon_id, err = %e, "failed to fetch addon versions");
            set_flash(
                &session,
                "Could not fetch addon versions. Please try again.",
                FlashType::Error,
            );
            return Ok(HttpResponse::SeeOther()
                .insert_header(("Location", format!("/quma/mods/{}", addon.parent_mod_id)))
                .finish());
        }
    };

    let latest_version = match versions.iter().max_by_key(|v| v.id) {
        Some(v) => v,
        None => {
            set_flash(
                &session,
                "No versions available for this addon",
                FlashType::Error,
            );
            return Ok(HttpResponse::SeeOther()
                .insert_header(("Location", format!("/quma/mods/{}", addon.parent_mod_id)))
                .finish());
        }
    };

    if latest_version.version == addon.version {
        set_flash(&session, "Addon is already up to date", FlashType::Info);
        return Ok(HttpResponse::SeeOther()
            .insert_header(("Location", format!("/quma/mods/{}", addon.parent_mod_id)))
            .finish());
    }

    // Check if the operation should be queued
    if let Some(resp) = try_queue_addon_op(
        &state,
        &session,
        &user,
        QueueAction::Update,
        addon.forge_addon_id,
        Some(latest_version.id),
        &addon.name,
        parent_forge_mod_id,
        &format!("/quma/mods/{}#queue", addon.parent_mod_id),
    )
    .await?
    {
        return Ok(resp);
    }

    // Update immediately
    let task_id =
        match state
            .tasks
            .start_if_not_running("Updating addon", &addon.name, addon.forge_addon_id)
        {
            Some(id) => id,
            None => {
                set_flash(
                    &session,
                    "This addon is already being updated",
                    FlashType::Warning,
                );
                return Ok(HttpResponse::SeeOther()
                    .insert_header(("Location", format!("/quma/mods/{}", addon.parent_mod_id)))
                    .finish());
            }
        };

    let tasks = state.tasks.clone();
    let forge = state.forge.clone();
    let dirs = Arc::clone(&state.dirs);
    let db = state.db.clone();
    let config = state.config_cloned();
    let version = latest_version.clone();
    let addon_name = addon.name.clone();
    let parent_mod_id = addon.parent_mod_id;
    let integrity_cache = state.integrity_cache.clone();
    let state_clone = state.clone();

    tokio::spawn(async move {
        let result = async {
            tasks.update_message(task_id, format!("Downloading {addon_name} update…"));

            let link = version
                .link
                .as_deref()
                .ok_or_else(|| anyhow::anyhow!("version has no download link"))?;
            let tmp_dir = tempfile::tempdir()?;
            let archive_path = tmp_dir.path().join("addon.zip");
            forge.download_file(link, &archive_path).await?;

            tasks.update_message(task_id, format!("Extracting {addon_name} update…"));

            let staging = crate::ops::owned_staging_tempdir(&dirs)?;
            let layout = crate::spt::layout::detect_layout(&dirs.spt_server)?;
            let (staging, extracted) = actix_web::web::block(move || {
                let _archive_owner = tmp_dir;
                let extracted = crate::spt::mods::extract_mod_for_layout(
                    &archive_path,
                    staging.path(),
                    layout,
                )?;
                Ok::<_, anyhow::Error>((staging, extracted))
            })
            .await??;

            let prepared = prepare_runtime_update(&state_clone).await?;
            let db_check = db.clone();
            let expected_addon = addon_identity.clone();
            let expected_parent = parent_identity.clone();
            actix_web::web::block(move || {
                let db = db_check.lock();
                let current_addon = db.get_addon(addon_db_id)?.ok_or_else(|| {
                    anyhow::anyhow!("stale addon update: addon was removed during download")
                })?;
                let addon_files = db.get_files_for_addon(addon_db_id)?;
                let current_parent = db.get_mod(current_addon.parent_mod_id)?.ok_or_else(|| {
                    anyhow::anyhow!("stale addon update: parent was removed during download")
                })?;
                let parent_files = db.get_files_for_mod(current_parent.id)?;
                anyhow::ensure!(
                    crate::ops::metadata_addon(&current_addon, &addon_files) == expected_addon
                        && crate::ops::metadata_mod(&current_parent, &parent_files) == expected_parent,
                    "stale addon update: addon, parent, constraint, or file claims changed during download"
                );
                Ok::<_, anyhow::Error>(())
            })
            .await??;
            anyhow::ensure!(
                crate::spt::detect::read_spt_version(&dirs.spt_server)?.spt_version == source_spt_version
                    && crate::spt::layout::detect_layout(&dirs.spt_server)? == source_layout,
                "stale addon update: SPT version or runtime layout changed during download"
            );
            crate::ops::apply_addon_update_owned_stage(
                prepared,
                db,
                dirs.as_ref().clone(),
                config,
                staging,
                extracted,
                addon_db_id,
                version.id,
                version.version.clone(),
                version.mod_version_constraint.clone(),
                addon.forge_addon_id,
            )
            .await?;
            Ok::<_, anyhow::Error>(())
        }
        .await;

        match result {
            Ok(_) => {
                state_clone.clear_fika_items();
                tasks.complete(task_id, "Addon updated successfully".to_string());
                integrity_cache.invalidate();
                state_clone.regenerate_convoy();
            }
            Err(e) => {
                tracing::error!(task_id, addon = %addon_name, parent_mod_id, err = %e, "addon update failed");
                tasks.fail(task_id, format!("Update failed: {e}"));
            }
        }
    });

    set_flash(&session, "Addon update started", FlashType::Success);
    Ok(HttpResponse::SeeOther()
        .insert_header(("Location", format!("/quma/mods/{}", addon.parent_mod_id)))
        .finish())
}

pub async fn remove_addon(
    form: Form<AddonActionForm>,
    state: Data<AppState>,
    req: HttpRequest,
    session: Session,
    path: Path<i64>,
) -> actix_web::Result<HttpResponse> {
    let user = require_auth(&req)?;
    require_permission(&user, Permission::ModsRemove)?;
    if !crate::web::csrf::validate_token(&session, &form.csrf_token) {
        return Err(WebError::Forbidden.into());
    }

    let addon_db_id = path.into_inner();

    // Get addon info
    let db = state.db.clone();
    let addon = web::block(move || {
        let db = db.lock();
        db.get_addon(addon_db_id)
    })
    .await
    .map_err(WebError::from)?
    .map_err(WebError::from)?;

    let addon = match addon {
        Some(a) => a,
        None => {
            set_flash(&session, "Addon not found", FlashType::Error);
            return Ok(HttpResponse::SeeOther()
                .insert_header(("Location", "/quma/mods"))
                .finish());
        }
    };

    let parent_mod_id = addon.parent_mod_id;

    // Check if the operation should be queued
    let parent_forge_mod_id_opt = {
        let db = state.db.lock();
        db.get_mod(parent_mod_id)
            .ok()
            .flatten()
            .and_then(|m| m.forge_mod_id)
    };
    if let Some(parent_forge_mod_id) = parent_forge_mod_id_opt {
        if let Some(resp) = try_queue_addon_op(
            &state,
            &session,
            &user,
            QueueAction::Remove,
            addon.forge_addon_id,
            None,
            &addon.name,
            parent_forge_mod_id,
            &format!("/quma/mods/{}#queue", parent_mod_id),
        )
        .await?
        {
            return Ok(resp);
        }
    }

    let dirs = Arc::clone(&state.dirs);
    let config = state.config_cloned();

    let transition = crate::server_transition::acquire(&dirs)
        .await
        .map_err(WebError::from)?;
    let prepared = crate::server_transition::prepare_update(
        transition,
        &config,
        &dirs,
        state.container_mgr.as_deref(),
        Some(state.svm.clone()),
    )
    .await
    .map_err(WebError::from)?;
    let state_guard = state.clone();
    let result = web::block(move || {
        prepared.validate(&dirs)?;
        let db = open_writer_database(&state_guard, &dirs)?;
        crate::ops::remove_addon_by_id(&prepared, &db, &dirs, &config, addon_db_id)
    })
    .await
    .map_err(WebError::from)?;

    match result {
        Ok(_) => {
            set_flash(&session, "Addon removed successfully", FlashType::Success);
            state.integrity_cache.invalidate();
            state.regenerate_convoy();
            state.clear_fika_items();
        }
        Err(e) => {
            tracing::error!(addon_db_id, err = %e, "addon removal failed");
            set_flash(
                &session,
                &format!("Failed to remove addon: {e}"),
                FlashType::Error,
            );
        }
    }

    Ok(HttpResponse::SeeOther()
        .insert_header(("Location", format!("/quma/mods/{}", parent_mod_id)))
        .finish())
}

pub async fn toggle_addon_disable(
    form: Form<AddonActionForm>,
    state: Data<AppState>,
    req: HttpRequest,
    session: Session,
    path: Path<i64>,
) -> actix_web::Result<HttpResponse> {
    let user = require_auth(&req)?;
    require_permission(&user, Permission::ModsDisable)?;
    if !crate::web::csrf::validate_token(&session, &form.csrf_token) {
        return Err(WebError::Forbidden.into());
    }

    let addon_db_id = path.into_inner();

    // Get addon info
    let db = state.db.clone();
    let addon = web::block(move || {
        let db = db.lock();
        db.get_addon(addon_db_id)
    })
    .await
    .map_err(WebError::from)?
    .map_err(WebError::from)?;

    let addon = match addon {
        Some(a) => a,
        None => {
            set_flash(&session, "Addon not found", FlashType::Error);
            return Ok(HttpResponse::SeeOther()
                .insert_header(("Location", "/quma/mods"))
                .finish());
        }
    };

    let parent_mod_id = addon.parent_mod_id;
    let is_disabled = addon.disabled;
    let dirs = Arc::clone(&state.dirs);
    let config = state.config_cloned();
    let transition = crate::server_transition::acquire(&dirs)
        .await
        .map_err(WebError::from)?;
    let prepared = crate::server_transition::prepare_update(
        transition,
        &config,
        &dirs,
        state.container_mgr.as_deref(),
        Some(state.svm.clone()),
    )
    .await
    .map_err(WebError::from)?;
    let state_guard = state.clone();

    let result = if is_disabled {
        web::block(move || -> std::result::Result<(), WebError> {
            prepared.validate(&dirs).map_err(WebError::from)?;
            let _overlay_guard = state_guard.svm.write();
            require_unmounted_overlay(&state_guard)?;
            let db = open_writer_database(&state_guard, &dirs)?;
            crate::ops::enable_addon_under_transition(&prepared, &db, &dirs, &config, addon_db_id)
                .map_err(WebError::from)
        })
        .await
        .map_err(WebError::from)?
    } else {
        web::block(move || -> std::result::Result<(), WebError> {
            prepared.validate(&dirs).map_err(WebError::from)?;
            let _overlay_guard = state_guard.svm.write();
            require_unmounted_overlay(&state_guard)?;
            let db = open_writer_database(&state_guard, &dirs)?;
            crate::ops::disable_addon_under_transition(&prepared, &db, &dirs, &config, addon_db_id)
                .map_err(WebError::from)
        })
        .await
        .map_err(WebError::from)?
    };

    match result {
        Ok(_) => {
            let msg = if is_disabled {
                "Addon enabled successfully"
            } else {
                "Addon disabled successfully"
            };
            set_flash(&session, msg, FlashType::Success);
            state.integrity_cache.invalidate();
            state.regenerate_convoy();
            state.clear_fika_items();
        }
        Err(e) => {
            tracing::error!(addon_db_id, err = %e, "addon toggle failed");
            set_flash(
                &session,
                &format!("Failed to toggle addon: {e}"),
                FlashType::Error,
            );
        }
    }

    Ok(HttpResponse::SeeOther()
        .insert_header(("Location", format!("/quma/mods/{}", parent_mod_id)))
        .finish())
}

pub async fn integrity_json(
    state: Data<AppState>,
    req: HttpRequest,
) -> actix_web::Result<HttpResponse> {
    let peer = req.peer_addr();
    let is_loopback = peer.is_some_and(|addr| addr.ip().is_loopback());
    if !is_loopback {
        return Ok(HttpResponse::Forbidden().finish());
    }
    match state.integrity_cache.get() {
        Some(report) => Ok(HttpResponse::Ok().json(report)),
        None => Ok(HttpResponse::ServiceUnavailable().finish()),
    }
}

// ── Groups Tab ────────────────────────────────────────────────────────────

#[derive(Clone)]
struct AvailableMod {
    id: i64,
    name: String,
}

struct GroupMember {
    id: i64,
    name: String,
    has_client_files: bool,
}

#[derive(Template)]
#[template(path = "mods/partials/group_card.html")]
struct GroupCardTemplate {
    index: usize,
    predefined: String,
    name: String,
    slug: String,
    tier: String,
    exclude_headless: bool,
    members: Vec<GroupMember>,
    available_mods: Vec<AvailableMod>,
}

#[derive(Template)]
#[template(path = "mods/partials/groups.html")]
struct GroupsPartialTemplate {
    csrf_token: String,
    groups: Vec<GroupCardTemplate>,
    next_index: usize,
}

fn mods_with_client_files(
    db: &crate::db::Database,
) -> Result<Vec<(i64, String, bool)>, anyhow::Error> {
    let mods = db.list_mods()?;
    let mut result = Vec::new();
    for m in &mods {
        let files = db.get_files_for_mod(m.id)?;
        let has_client = files.iter().any(|f| f.file_path.starts_with("BepInEx/"));
        result.push((m.id, m.name.clone(), has_client));
    }
    Ok(result)
}

async fn fetch_mods_with_client_files(
    state: &AppState,
) -> Result<Vec<(i64, String, bool)>, WebError> {
    let db = state.db.clone();
    web::block(move || {
        let db = db.lock();
        mods_with_client_files(&db)
    })
    .await
    .map_err(WebError::from)?
    .map_err(WebError::from)
}

async fn render_groups_tab(state: &AppState, csrf_token: &str) -> Result<String, WebError> {
    let all_mods = fetch_mods_with_client_files(state).await?;

    let db = state.db.clone();
    let db_groups = web::block(move || {
        let db = db.lock();
        db.list_groups()
    })
    .await
    .map_err(WebError::from)?
    .map_err(WebError::from)?;

    let mut assigned: std::collections::HashSet<i64> = std::collections::HashSet::new();
    for group in &db_groups {
        let db = state.db.clone();
        let group_id = group.id;
        let members = web::block(move || {
            let db = db.lock();
            db.get_mods_in_group(group_id)
        })
        .await
        .map_err(WebError::from)?
        .map_err(WebError::from)?;
        for m in members {
            assigned.insert(m.id);
        }
    }

    let mod_lookup: std::collections::HashMap<i64, (&str, bool)> = all_mods
        .iter()
        .map(|(id, name, has_client)| (*id, (name.as_str(), *has_client)))
        .collect();

    let mut group_cards: Vec<GroupCardTemplate> = Vec::new();
    let mut card_index: usize = 0;

    // Virtual "default" card
    {
        let default_members: Vec<GroupMember> = all_mods
            .iter()
            .filter(|(id, _, has_client)| *has_client && !assigned.contains(id))
            .map(|(id, name, _)| GroupMember {
                id: *id,
                name: name.clone(),
                has_client_files: true,
            })
            .collect();

        group_cards.push(GroupCardTemplate {
            index: card_index,
            predefined: "default".to_string(),
            name: "Default".to_string(),
            slug: "default".to_string(),
            tier: "required".to_string(),
            exclude_headless: false,
            members: default_members,
            available_mods: Vec::new(),
        });
        card_index += 1;
    }

    // DB groups
    for group in db_groups {
        let db = state.db.clone();
        let group_id = group.id;
        let db_members = web::block(move || {
            let db = db.lock();
            db.get_mods_in_group(group_id)
        })
        .await
        .map_err(WebError::from)?
        .map_err(WebError::from)?;

        let members: Vec<GroupMember> = db_members
            .iter()
            .map(|m| {
                if let Some(&(name, has_client)) = mod_lookup.get(&m.id) {
                    GroupMember {
                        id: m.id,
                        name: name.to_string(),
                        has_client_files: has_client,
                    }
                } else {
                    GroupMember {
                        id: m.id,
                        name: format!("Mod #{}", m.id),
                        has_client_files: false,
                    }
                }
            })
            .collect();

        let member_ids: Vec<i64> = db_members.iter().map(|m| m.id).collect();

        let card_available: Vec<AvailableMod> = all_mods
            .iter()
            .filter(|(id, _, has_client)| {
                *has_client && (!assigned.contains(id) || member_ids.contains(id))
            })
            .map(|(id, name, _)| AvailableMod {
                id: *id,
                name: name.clone(),
            })
            .collect();

        group_cards.push(GroupCardTemplate {
            index: card_index,
            predefined: String::new(),
            name: group.name.clone(),
            slug: group.slug.clone(),
            tier: group.tier.clone(),
            exclude_headless: group.exclude_headless,
            members,
            available_mods: card_available,
        });
        card_index += 1;
    }

    let next_index = card_index;
    let tmpl = GroupsPartialTemplate {
        csrf_token: csrf_token.to_string(),
        groups: group_cards,
        next_index,
    };
    tmpl.render().map_err(WebError::from)
}

pub async fn groups_partial(
    state: Data<AppState>,
    req: HttpRequest,
    session: Session,
) -> actix_web::Result<HttpResponse> {
    let user = require_auth(&req)?;
    require_permission(&user, Permission::ConvoyManage)?;
    let csrf_token = crate::web::csrf::get_or_create_token(&session);

    let html = render_groups_tab(&state, &csrf_token).await?;
    Ok(HttpResponse::Ok()
        .content_type("text/html; charset=utf-8")
        .body(html))
}

#[derive(serde::Deserialize)]
pub struct NewGroupQuery {
    #[serde(default)]
    index: usize,
}

pub async fn new_group_card(
    state: Data<AppState>,
    req: HttpRequest,
    session: Session,
    query: Query<NewGroupQuery>,
) -> actix_web::Result<HttpResponse> {
    let user = require_auth(&req)?;
    require_permission(&user, Permission::ConvoyManage)?;
    let _csrf_token = crate::web::csrf::get_or_create_token(&session);

    let all_mods = fetch_mods_with_client_files(&state).await?;

    let db = state.db.clone();
    let db_groups = web::block(move || {
        let db = db.lock();
        db.list_groups()
    })
    .await
    .map_err(WebError::from)?
    .map_err(WebError::from)?;

    let mut assigned: std::collections::HashSet<i64> = std::collections::HashSet::new();
    for group in &db_groups {
        let db = state.db.clone();
        let group_id = group.id;
        let members = web::block(move || {
            let db = db.lock();
            db.get_mods_in_group(group_id)
        })
        .await
        .map_err(WebError::from)?
        .map_err(WebError::from)?;
        for m in members {
            assigned.insert(m.id);
        }
    }

    let available: Vec<AvailableMod> = all_mods
        .iter()
        .filter(|(id, _, has_client)| *has_client && !assigned.contains(id))
        .map(|(id, name, _)| AvailableMod {
            id: *id,
            name: name.clone(),
        })
        .collect();

    let tmpl = GroupCardTemplate {
        index: query.index,
        predefined: String::new(),
        name: String::new(),
        slug: String::new(),
        tier: "required".to_string(),
        exclude_headless: false,
        members: Vec::new(),
        available_mods: available,
    };

    Ok(HttpResponse::Ok()
        .content_type("text/html; charset=utf-8")
        .body(tmpl.render().map_err(WebError::from)?))
}

#[derive(serde::Deserialize)]
pub struct SaveGroupsRequest {
    csrf_token: String,
    groups: Vec<GroupData>,
}

#[derive(serde::Deserialize)]
pub struct GroupData {
    name: String,
    slug: String,
    tier: String,
    exclude_headless: bool,
    members: Vec<i64>,
}

pub async fn save_groups(
    state: Data<AppState>,
    req: HttpRequest,
    session: Session,
    body: web::Json<SaveGroupsRequest>,
) -> actix_web::Result<HttpResponse> {
    let user = require_auth(&req)?;
    require_permission(&user, Permission::ConvoyManage)?;

    if !crate::web::csrf::validate_token(&session, &body.csrf_token) {
        return Err(WebError::Forbidden.into());
    }

    let groups = body.into_inner().groups;
    let transition = crate::server_transition::acquire(&state.dirs)
        .await
        .map_err(|error| {
            let message = error.to_string();
            if message.contains("server operation busy") {
                WebError::UnprocessableEntity(format!("installation transition is busy: {message}"))
            } else {
                WebError::from(error)
            }
        })?;

    let db = state.db.clone();
    let dirs = state.dirs.clone();
    let group_count = web::block(move || {
        transition.validate(&dirs).map_err(WebError::from)?;
        let db = db.lock();
        if db
            .certification_dirty_reason()
            .map_err(WebError::from)?
            .is_some()
        {
            return Err(WebError::UnprocessableEntity(
                "headless source publication is unresolved; group changes are blocked".into(),
            ));
        }

        let client_mod_ids: std::collections::HashSet<i64> = mods_with_client_files(&db)?
            .into_iter()
            .filter(|(_, _, has_client)| *has_client)
            .map(|(id, _, _)| id)
            .collect();
        let mut processed_groups: Vec<(String, String, String, bool, Vec<i64>)> = Vec::new();
        for group in &groups {
            let name = group.name.trim();
            if name.is_empty() {
                continue;
            }
            let slug = if group.slug.trim().is_empty() {
                crate::config::slugify(name)
            } else {
                group.slug.trim().to_string()
            };
            let tier = if group.tier == "optional" {
                "optional".to_string()
            } else {
                "required".to_string()
            };
            let members = group
                .members
                .iter()
                .copied()
                .filter(|id| client_mod_ids.contains(id))
                .collect();
            processed_groups.push((
                name.to_string(),
                slug,
                tier,
                group.exclude_headless,
                members,
            ));
        }

        let mut seen = std::collections::HashSet::new();
        for (_, _, _, _, members) in &mut processed_groups {
            members.retain(|id| seen.insert(*id));
        }

        let group_count = processed_groups.len();
        db.save_groups_atomic(&processed_groups)
            .map_err(WebError::from)?;
        Ok::<_, WebError>(group_count)
    })
    .await
    .map_err(WebError::from)??;

    tracing::info!(
        user = %user.username,
        group_count,
        "mod groups saved"
    );

    // Regenerate convoy catalog if convoy is enabled
    state.regenerate_convoy();

    set_flash(&session, "Mod groups saved", FlashType::Success);
    Ok(HttpResponse::Ok().json(serde_json::json!({
        "ok": true,
        "redirect": "/quma/mods#groups"
    })))
}
