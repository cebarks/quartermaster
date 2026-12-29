mod library;
mod lifecycle;
mod update_targets;
pub use lifecycle::{
    removal_preview_addon, removal_preview_mod, remove_addon, remove_mod, toggle_addon_disable,
    toggle_disable,
};

use actix_session::Session;
use actix_web::http::header;
use actix_web::web::{self, Data, Form, Html, Path, Query};
use actix_web::{HttpRequest, HttpResponse};
use askama::Template;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;

use crate::db::addons::InstalledAddon;
use crate::db::mods::{
    InstalledFile, InstalledMod, ModDependency, ModListFilter, ModSortColumn, ModStatusFilter,
    SortDirection,
};
use crate::db::rbac::Permission;
use crate::db::users::QueueAction;
use crate::forge::models::DependencyNode;
use crate::health::IntegrityHealth;
use crate::web::auth::{require_auth, require_permission, SessionUser};
use crate::web::error::WebError;
use crate::web::flash::{set_flash, take_flash, FlashMessage, FlashType};
use crate::web::nav::NavContext;
use crate::web::state::AppState;
use crate::web::update_cache::UpdateQuery;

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
    staged: Vec<String>,
}

impl ModListEntry {
    fn has_update_source(&self) -> bool {
        has_update_source(&self.mod_info)
    }

    fn update_row_key(&self) -> String {
        update_row_key(&self.mod_info)
    }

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
            staged: Vec::new(),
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
    active_tab: String,
    tab_content: String,
    library_query: String,
    group_query: String,
    group: String,
    groups: Vec<crate::db::mods::ModGroup>,
    sort_query: String,
}

#[derive(Template)]
#[template(path = "mods/detail.html")]
struct ModDetailTemplate {
    staged: Vec<String>,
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

fn has_update_source(local: &InstalledMod) -> bool {
    local.forge_mod_id.is_some() || local.source_url.is_some()
}

// Identifies the installed row, not its display label or offered target.
fn update_row_key(local: &InstalledMod) -> String {
    let identity = serde_json::json!([
        local.id,
        local.forge_mod_id,
        local.forge_version_id,
        local.version,
        local.source,
        local.source_url,
        local.disabled,
        local.installed_at,
        local.updated_at
    ]);
    format!("{:x}", Sha256::digest(identity.to_string()))
}

#[derive(serde::Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
enum UpdateStatus {
    Available { version: String, target: String },
    None,
    Unavailable,
}

struct UpdatesCarouselEntry {
    db_id: i64,
    source_link: Option<String>,
    name: String,
    current_version: String,
    new_version: String,
    target: String,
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
    targets: String,
    resolution_failed: bool,
    csrf_token: String,
}

#[derive(serde::Deserialize)]
pub struct CarouselQuery {
    index: Option<usize>,
}

#[derive(Template)]
#[template(path = "mods/partials/list_body.html")]
struct ListBodyTemplate {
    sort_query: String,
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
    pub tab: Option<String>,
    pub request_status: Option<String>,
    pub group: Option<String>,
    pub q: Option<String>,
    pub status: Option<String>,
    pub sort: Option<String>,
    pub dir: Option<String>,
}

impl ModListQuery {
    pub(super) fn library_suffix(&self) -> String {
        library::query_suffix(self)
    }
}

#[derive(Template)]
#[template(path = "mods/partials/install_search_results.html")]
struct InstallSearchResultsTemplate {
    search: super::common::ForgeSearch,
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
    compatibility_known: bool,
    failed: bool,
    show_all: bool,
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
        targets: "[]".into(),
        resolution_failed: false,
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
    let query = UpdateQuery::new(installed, &state.spt_info.spt_version);
    if let Some(cached) = state.update_cache.get(&query) {
        return Some(cached);
    }
    match query.fetch(&state.forge).await {
        Ok(data) => {
            state.update_cache.set(query, data.clone());
            Some(data)
        }
        Err(_) => None,
    }
}

/// Install/update always prepare protected staged work; lifecycle actions use their own confirmation path.
async fn try_queue_mod_op(
    state: &Data<AppState>,
    session: &Session,
    action: QueueAction,
    forge_mod_id: i64,
    version_id: Option<i64>,
    mod_name: &str,
    actor: &str,
) -> Result<Option<HttpResponse>, WebError> {
    match action {
        QueueAction::Remove | QueueAction::Enable | QueueAction::Disable => {
            return Err(WebError::BadRequest("use installed-state staging".into()))
        }
        QueueAction::Install | QueueAction::Update => {
            let version_id = version_id.ok_or(WebError::BadRequest("missing version_id".into()))?;
            let result = if action == QueueAction::Install {
                crate::queue::stage_and_queue_mod(
                    &state.forge,
                    &state.db,
                    &state.dirs,
                    &crate::queue::StageRequest {
                        forge_mod_id,
                        version_id,
                        mod_name,
                        slug: None,
                        queued_by: Some(actor),
                        metadata: None,
                    },
                )
                .await
            } else {
                crate::queue::stage_and_queue_update(
                    &state.forge,
                    &state.db,
                    &state.dirs,
                    forge_mod_id,
                    version_id,
                    mod_name,
                    Some(actor),
                )
                .await
            };
            let (message, kind) = staged_mod_feedback(mod_name, action, result);
            set_flash(session, &message, kind);
        }
    }

    Ok(Some(
        HttpResponse::SeeOther()
            .insert_header(("Location", "/quma/mods"))
            .finish(),
    ))
}

fn selected_target(version: &str, id: Option<i64>) -> String {
    match id {
        Some(id) => format!("version {version} (ID {id})"),
        None => format!("version {version}"),
    }
}

fn staged_mod_feedback(
    name: &str,
    action: QueueAction,
    result: anyhow::Result<crate::queue::StageResult>,
) -> (String, FlashType) {
    match result {
        Ok(receipt) => {
            let target = selected_target(&receipt.version, receipt.version_id);
            let mut message =
                if receipt.target_state == crate::queue::stage::TargetState::AlreadyInstalled {
                    format!("{name}: already installed {target}; no staged work or Apply required")
                } else {
                    format!(
                        "{name}: {} {} to {target} (+ {} dependencies); awaiting reviewed Apply",
                        if receipt.already_staged {
                            "already staged"
                        } else {
                            "staged"
                        },
                        action.as_str(),
                        receipt.dep_count
                    )
                };
            if let Some(warning) = receipt.warning {
                message.push_str(&format!(". Warning: {warning}"));
                (message, FlashType::Warning)
            } else {
                (message, FlashType::Success)
            }
        }
        Err(error) => (
            format!("{name}: failed to stage {}: {error}", action.as_str()),
            FlashType::Error,
        ),
    }
}

/// Add-on install/update always stage. Lifecycle actions use exact installed-state consent.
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
    match action {
        QueueAction::Remove | QueueAction::Enable | QueueAction::Disable => {
            return Err(WebError::BadRequest("use installed-state staging".into()))
        }
        QueueAction::Install | QueueAction::Update => {
            let version_id = version_id.ok_or(WebError::BadRequest("missing version_id".into()))?;
            let result = crate::queue::stage_and_queue_addon(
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
            .await;
            match result {
                Ok(receipt) => set_flash(
                    session,
                    &format!(
                        "{addon_name}: {} {} to {}; awaiting reviewed Apply",
                        if receipt.linked {
                            "already staged"
                        } else {
                            "staged"
                        },
                        action.as_str(),
                        selected_target(&receipt.version, receipt.version_id)
                    ),
                    FlashType::Success,
                ),
                Err(error) => set_flash(
                    session,
                    &format!("{addon_name}: failed to stage {}: {error}", action.as_str()),
                    FlashType::Error,
                ),
            }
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

    let active_tab = match query.tab.as_deref() {
        Some("requests") => "requests",
        Some("staged") if user.has_permission(Permission::QueueManage) => "staged",
        _ => "installed",
    }
    .to_string();
    let group = query.group.clone().unwrap_or_default();
    let library_query = query.library_suffix();
    let sort_query = library::sort_suffix(&query);
    let group_query = library::query_suffix(&ModListQuery {
        group: None,
        tab: None,
        request_status: None,
        q: query.q.clone(),
        status: query.status.clone(),
        sort: query.sort.clone(),
        dir: query.dir.clone(),
    });
    let tab_content = match active_tab.as_str() {
        "requests" => {
            super::requests::render_requests_tab(
                &state,
                user.clone(),
                &session,
                query.request_status.as_deref(),
                &library_query,
            )
            .await?
        }
        "staged" => super::queue::render_queue_content(&state, user.clone(), &session).await?,
        _ if group == "edit" => {
            require_permission(&user, Permission::ConvoyManage)?;
            render_groups_tab(&state, &csrf_token).await?
        }
        _ => String::new(),
    };
    if active_tab != "installed" || group == "edit" {
        return Ok(Html::new(
            ModListTemplate {
                user,
                infrastructure: vec![],
                nav: NavContext::from_state(&state),
                mods: vec![],
                grand_total_size: 0,
                spt_version: state.spt_info.spt_version.clone(),
                tarkov_version: state.spt_info.tarkov_version.clone(),
                flash,
                csrf_token,
                filter_q,
                filter_status,
                sort_column: sc,
                sort_dir: sd,
                has_any_mods: false,
                active_tab,
                tab_content,
                library_query,
                group,
                groups: vec![],
                sort_query,
                group_query,
            }
            .render()
            .map_err(WebError::from)?,
        ));
    }
    let can_review = user.has_permission(Permission::QueueManage);
    let can_group = user.has_permission(Permission::ConvoyManage);
    let selected_group = group.clone();
    let (all_unfiltered, filtered_entries, addon_counts, all_files, excluded_mods, staged, groups) =
        web::block(move || {
            let db = db.lock();
            let all = db.list_mods_with_file_counts()?;
            let mut filtered = db.list_mods_filtered(&filter)?;
            if can_group {
                library::filter_group(&db, &mut filtered, Some(&selected_group))?;
            }
            let staged = if can_review {
                library::staged_labels(&db)?
            } else {
                Default::default()
            };
            let groups = if can_group { db.list_groups()? } else { vec![] };
            let addon_counts = db.count_addons_by_mod()?;
            let files = db.get_all_tracked_files()?;
            // build set of mod IDs excluded from headless
            let excluded: std::collections::HashSet<i64> = all
                .iter()
                .filter(|(m, _, _)| crate::ops::is_excluded_from_headless(&db, m.id))
                .filter_map(|(m, _, _)| m.forge_mod_id)
                .collect();
            Ok::<_, anyhow::Error>((all, filtered, addon_counts, files, excluded, staged, groups))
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

    let mut mods = mods;
    let mut infrastructure = infrastructure;
    for entry in mods.iter_mut().chain(infrastructure.iter_mut()) {
        entry.staged = staged.get(&entry.mod_info.id).cloned().unwrap_or_default();
    }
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
        active_tab,
        tab_content,
        library_query,
        group,
        groups,
        sort_query,
        group_query,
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

    let can_review = user.has_permission(Permission::QueueManage);
    let (mod_info, archive_files, runtime_files, dependencies, addons, staged) =
        web::block(move || {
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
            let staged = if can_review {
                library::staged_labels(&db)?
                    .remove(&mod_id)
                    .unwrap_or_default()
            } else {
                vec![]
            };
            Ok::<_, anyhow::Error>((
                mod_info,
                archive_files,
                runtime_files,
                dep_entries,
                addons,
                staged,
            ))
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
        staged,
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
            if github_update(&state, m).await.is_some() {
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
) -> actix_web::Result<HttpResponse> {
    let user = require_auth(&req)?;
    require_permission(&user, Permission::ModsUpdate)?;
    let installed = list_installed_mods(state.db.clone()).await?;
    let mut offers = update_targets::offers(&state, &installed).await;
    let mut entries = BTreeMap::new();
    for local in installed.iter().filter(|m| has_update_source(m)) {
        let status = match offers.remove(&local.id) {
            Some(Ok(Some(candidate))) => UpdateStatus::Available {
                // Preserve i64 identities without decoding numbers in a browser.
                target: serde_json::to_string(&candidate.target).map_err(WebError::from)?,
                version: candidate.target.version,
            },
            Some(Err(_)) => UpdateStatus::Unavailable,
            _ => UpdateStatus::None,
        };
        entries.insert(update_row_key(local), status);
    }
    Ok(HttpResponse::Ok()
        .insert_header((header::CACHE_CONTROL, "no-store"))
        .json(entries))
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
    let installed = list_installed_mods(state.db.clone()).await?;
    let mut offers = update_targets::offers(&state, &installed).await;
    let resolution_failed = offers.values().any(Result::is_err);
    let mut updatable: Vec<_> = installed
        .into_iter()
        .filter_map(|local| {
            offers
                .remove(&local.id)
                .and_then(Result::ok)
                .flatten()
                .map(|candidate| (local, candidate))
        })
        .collect();
    updatable.sort_by_key(|(local, _)| local.name.to_lowercase());
    let total = updatable.len();
    if total == 0 {
        let mut template = empty_carousel(user, csrf_token);
        template.resolution_failed = resolution_failed;
        return Ok(Html::new(template.render().map_err(WebError::from)?));
    }
    let targets =
        serde_json::to_string(&updatable.iter().map(|(_, c)| &c.target).collect::<Vec<_>>())
            .map_err(WebError::from)?;
    let index = query.index.unwrap_or(0) % total;
    let (local, candidate) = &updatable[index];
    let spt_version = if local.forge_mod_id.is_some() {
        update_targets::forge_version(&state, local, &candidate.target)
            .await
            .ok()
            .and_then(|v| v.spt_version)
    } else {
        None
    };
    let source_link = if let Some(id) = local.forge_mod_id {
        local
            .slug
            .as_ref()
            .map(|slug| format!("https://sp-mod.com/mod/{id}/{slug}"))
    } else {
        local
            .source_url
            .as_deref()
            .and_then(crate::github::parse_release_url)
            .map(|r| format!("https://github.com/{}/{}/releases/latest", r.owner, r.repo))
    };
    let entry = UpdatesCarouselEntry {
        db_id: local.id,
        source_link,
        name: local.name.clone(),
        current_version: local.version.clone(),
        new_version: candidate.target.version.clone(),
        target: serde_json::to_string(&candidate.target).map_err(WebError::from)?,
        update_reason: candidate.reason.clone(),
        spt_version,
        fika_compat: candidate.fika.clone(),
        download_size: candidate.download_size,
        csrf_token: csrf_token.clone(),
    };
    let template = UpdatesCarouselTemplate {
        user,
        entry: Some(entry),
        total,
        index,
        prev_index: if index == 0 { total - 1 } else { index - 1 },
        next_index: (index + 1) % total,
        targets,
        resolution_failed,
        csrf_token,
    };
    Ok(Html::new(template.render().map_err(WebError::from)?))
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

    let search = super::common::forge_search(&state.forge, q).await;
    let tmpl = InstallSearchResultsTemplate { search };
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

    let fetch = |spt_version| {
        let request = state.forge.get_versions(mod_id, spt_version);
        async move {
            tokio::time::timeout(super::common::FORGE_LOOKUP_BUDGET, request)
                .await
                .ok()
                .and_then(Result::ok)
        }
    };
    let spt_version = Some(state.spt_info.spt_version.as_str());
    let (versions, compatible) = if show_all {
        tokio::join!(fetch(None), fetch(spt_version))
    } else {
        (fetch(spt_version).await, None)
    };
    let compatible_ids = compatible.iter().flatten().map(|v| v.id).collect();
    let tmpl = VersionListTemplate {
        failed: versions.is_none(),
        versions: versions.unwrap_or_default(),
        compatible_ids,
        compatibility_known: !show_all || compatible.is_some(),
        show_all,
    };
    Ok(Html::new(tmpl.render().map_err(WebError::from)?))
}

async fn install_mod_from_url(
    url: &str,
    state: &Data<AppState>,
    session: &Session,
    actor: &str,
) -> actix_web::Result<HttpResponse> {
    let mod_name = crate::ops::derive_name_from_url(url);
    let result = crate::queue::stage_url(
        &state.forge,
        &state.db,
        &state.dirs,
        &crate::queue::UrlStageRequest {
            url,
            name: &mod_name,
            version: "unknown",
            installed_id: None,
            queued_by: Some(actor),
        },
    )
    .await;
    match result {
        Ok(receipt) => set_flash(
            session,
            &format!(
                "{mod_name}: {} install; awaiting reviewed Apply",
                if receipt.linked {
                    "Already staged"
                } else {
                    "Staged"
                }
            ),
            FlashType::Success,
        ),
        Err(error) => set_flash(
            session,
            &format!("{mod_name}: staging failed: {error}"),
            FlashType::Error,
        ),
    }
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

    let requested_version_id = form
        .version_id
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(|value| {
            value
                .parse::<i64>()
                .ok()
                .filter(|id| *id > 0)
                .ok_or_else(|| {
                    WebError::BadRequest(
                        "Invalid version pin. Choose the mod version again.".into(),
                    )
                })
        })
        .transpose()?;

    // URL install — skip Forge resolution entirely.
    if mod_ref.starts_with("http://") || mod_ref.starts_with("https://") {
        if requested_version_id.is_some() {
            return Err(WebError::BadRequest("An archive URL cannot be used with a Forge version pin. Choose the mod and version again.".into()).into());
        }
        return install_mod_from_url(mod_ref, &state, &session, &user.username).await;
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

    // Stage installs independently of runtime and the automatic CLI queue setting.
    if let Some(resp) = try_queue_mod_op(
        &state,
        &session,
        QueueAction::Install,
        mod_id,
        Some(version.id),
        &mod_info.name,
        &user.username,
    )
    .await?
    {
        return Ok(resp);
    }

    Err(WebError::BadRequest("Staging did not produce a response".into()).into())
}

/// The newer GitHub release for a mod, if there is one.
///
/// `None` covers every "no update to offer" case: not a GitHub release URL,
/// already current, or GitHub unreachable.
async fn github_update(
    state: &AppState,
    installed: &InstalledMod,
) -> Option<crate::github::LatestRelease> {
    let r = crate::github::parse_release_url(installed.source_url.as_deref()?)?;
    let rel = state.github.latest_cached(&r).await?;
    (rel.version != crate::github::normalize_version(&installed.version)).then_some(rel)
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

#[cfg(test)]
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

#[derive(serde::Deserialize)]
pub struct UpdateSelectionForm {
    csrf_token: String,
    target: Option<String>,
}

#[derive(serde::Deserialize)]
pub struct BulkUpdateSelectionForm {
    csrf_token: String,
    targets: Option<String>,
}

pub async fn update_mod(
    state: Data<AppState>,
    path: Path<i64>,
    req: HttpRequest,
    session: Session,
    form: Form<UpdateSelectionForm>,
) -> actix_web::Result<HttpResponse> {
    let user = require_auth(&req)?;
    require_permission(&user, Permission::ModsUpdate)?;
    if !crate::web::csrf::validate_token(&session, &form.csrf_token) {
        return Err(WebError::Forbidden.into());
    }
    let id = path.into_inner();
    let db = state.db.clone();
    let installed = web::block(move || db.lock().get_mod(id))
        .await
        .map_err(WebError::from)?
        .map_err(WebError::from)?
        .ok_or(WebError::NotFound)?;
    let result = async {
        anyhow::ensure!(
            update_targets::eligible(&state, &installed),
            "mod is no longer eligible; refresh selection"
        );
        let candidate = if let Some(raw) = &form.target {
            let offered: update_targets::OfferedTarget = serde_json::from_str(raw)?;
            let candidate = update_targets::resolve(&state, std::slice::from_ref(&installed))
                .await
                .remove(&id)
                .ok_or_else(|| anyhow::anyhow!("root is no longer eligible; refresh selection"))??
                .ok_or_else(|| anyhow::anyhow!("update is no longer offered; refresh selection"))?;
            anyhow::ensure!(
                offered == candidate.target,
                "offered target changed; refresh selection"
            );
            Some(candidate)
        } else {
            update_targets::direct(&state, &installed).await?
        };
        match candidate {
            Some(candidate) => {
                update_targets::stage(&state, &installed, &candidate, &user.username).await
            }
            None => Ok((
                format!("{}: no compatible newer update available", installed.name),
                FlashType::Info,
                false,
            )),
        }
    }
    .await;
    let (message, kind) = match result {
        Ok((message, kind, _)) => (message, kind),
        Err(error) => (
            format!("{}: failed to stage update: {error:#}", installed.name),
            FlashType::Error,
        ),
    };
    set_flash(&session, &message, kind);
    Ok(HttpResponse::SeeOther()
        .insert_header(("Location", format!("/quma/mods/{id}")))
        .finish())
}

#[derive(Template)]
#[template(path = "mods/partials/stage_result.html")]
struct StageResultsTemplate {
    messages: Vec<String>,
    can_review: bool,
}

#[derive(Template)]
#[template(path = "mods/stage_result.html")]
struct StageResultsPage {
    results_html: String,
}

pub async fn update_all_mods(
    state: Data<AppState>,
    req: HttpRequest,
    session: Session,
    form: Form<BulkUpdateSelectionForm>,
) -> actix_web::Result<HttpResponse> {
    let user = require_auth(&req)?;
    require_permission(&user, Permission::ModsUpdate)?;
    if !crate::web::csrf::validate_token(&session, &form.csrf_token) {
        return Err(WebError::Forbidden.into());
    }
    let selected = update_targets::parse_selection(form.targets.as_deref())
        .map_err(|error| WebError::BadRequest(error.to_string()))?;
    let installed = list_installed_mods(state.db.clone()).await?;
    let locals: std::collections::BTreeMap<_, _> = installed.iter().map(|m| (m.id, m)).collect();
    let eligible: Vec<_> = installed
        .iter()
        .filter(|m| {
            update_targets::eligible(&state, m)
                && selected.as_ref().is_none_or(|s| s.contains_key(&m.id))
        })
        .cloned()
        .collect();
    let ids: Vec<_> = selected
        .as_ref()
        .map(|s| s.keys().copied().collect())
        .unwrap_or_else(|| eligible.iter().map(|m| m.id).collect());
    let mut candidates = update_targets::resolve(&state, &eligible).await;
    let mut messages = Vec::new();
    let mut staged = false;
    for id in ids {
        let name = locals
            .get(&id)
            .map(|m| m.name.clone())
            .unwrap_or_else(|| format!("Mod #{id}"));
        let Some(local) = locals
            .get(&id)
            .filter(|m| update_targets::eligible(&state, m))
        else {
            messages.push(format!(
                "{name}: root is no longer eligible; refresh selection"
            ));
            continue;
        };
        let candidate = match candidates.remove(&id) {
            Some(Ok(Some(candidate))) => candidate,
            Some(Err(error)) => {
                messages.push(format!("{name}: failed to resolve update: {error:#}"));
                continue;
            }
            _ => {
                if selected.is_some() {
                    messages.push(format!(
                        "{name}: update is no longer offered; refresh selection"
                    ));
                }
                continue;
            }
        };
        if selected
            .as_ref()
            .and_then(|s| s.get(&id))
            .is_some_and(|target| *target != candidate.target)
        {
            messages.push(format!("{name}: offered target changed; refresh selection"));
            continue;
        }
        match update_targets::stage(&state, local, &candidate, &user.username).await {
            Ok((message, _, pending)) => {
                messages.push(message);
                staged |= pending;
            }
            Err(error) => messages.push(format!("{name}: failed to stage update: {error:#}")),
        }
    }
    if messages.is_empty() {
        messages.push("No compatible updates available".into());
    }
    let results_html = StageResultsTemplate {
        messages,
        can_review: staged && user.has_permission(Permission::QueueManage),
    }
    .render()
    .map_err(WebError::from)?;
    if req
        .headers()
        .get("HX-Request")
        .is_some_and(|value| value == "true")
    {
        return Ok(HttpResponse::Ok()
            .content_type("text/html; charset=utf-8")
            .insert_header(("HX-Retarget", "#mods-tab-content"))
            .insert_header(("HX-Reswap", "innerHTML"))
            .body(results_html));
    }
    Ok(HttpResponse::Ok()
        .content_type("text/html; charset=utf-8")
        .body(
            StageResultsPage { results_html }
                .render()
                .map_err(WebError::from)?,
        ))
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

    let can_review = user.has_permission(Permission::QueueManage);
    let can_group = user.has_permission(Permission::ConvoyManage);
    let selected_group = query.group.clone();
    let (filtered_entries, addon_counts, all_files, excluded_mods, staged) =
        web::block(move || {
            let db = db.lock();
            let mut filtered = db.list_mods_filtered(&filter)?;
            if can_group {
                library::filter_group(&db, &mut filtered, selected_group.as_deref())?;
            }
            let staged = if can_review {
                library::staged_labels(&db)?
            } else {
                Default::default()
            };
            let addon_counts = db.count_addons_by_mod()?;
            let files = db.get_all_tracked_files()?;
            // Only displayed rows need exclusion badges; do not reload the full library.
            let excluded: std::collections::HashSet<i64> = filtered
                .iter()
                .filter(|(m, _, _)| crate::ops::is_excluded_from_headless(&db, m.id))
                .filter_map(|(m, _, _)| m.forge_mod_id)
                .collect();
            Ok::<_, anyhow::Error>((filtered, addon_counts, files, excluded, staged))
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

    let mut mods = mods;
    for entry in &mut mods {
        entry.staged = staged.get(&entry.mod_info.id).cloned().unwrap_or_default();
    }
    let grand_total_size: i64 = mods.iter().map(|m| m.total_size).sum();

    let tmpl = ListBodyTemplate {
        sort_query: library::sort_suffix(&query),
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
        &format!("/quma/mods/{}", parent_mod_db_id),
    )
    .await?
    {
        return Ok(resp);
    }

    Err(WebError::BadRequest("Staging did not produce a response".into()).into())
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

    let db = state.db.clone();
    let same_owners = web::block(move || {
        let db = db.lock();
        let current = db
            .get_addon(addon_db_id)?
            .ok_or(rusqlite::Error::QueryReturnedNoRows)?;
        let parent = db
            .get_mod(current.parent_mod_id)?
            .ok_or(rusqlite::Error::QueryReturnedNoRows)?;
        Ok::<_, rusqlite::Error>(
            crate::ops::metadata_addon(&current, &db.get_files_for_addon(addon_db_id)?)
                == addon_identity
                && crate::ops::metadata_mod(&parent, &db.get_files_for_mod(parent.id)?)
                    == parent_identity,
        )
    })
    .await
    .map_err(WebError::from)?
    .map_err(WebError::from)?;
    if !same_owners
        || crate::spt::detect::read_spt_version(&state.dirs.spt_server)
            .map_err(WebError::from)?
            .spt_version
            != source_spt_version
        || crate::spt::layout::detect_layout(&state.dirs.spt_server).map_err(WebError::from)?
            != source_layout
    {
        return Err(WebError::BadRequest(
            "stale addon update: source or owner changed during version lookup".into(),
        )
        .into());
    }

    // Preparation captures these owners again and revalidates after archive download.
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
    Err(WebError::BadRequest("Staging did not produce a response".into()).into())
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
