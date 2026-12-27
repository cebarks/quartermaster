use actix_session::Session;
use actix_web::web::{self, Data, Form, Html, Path, Query};
use actix_web::{HttpRequest, HttpResponse};
use askama::Template;

use crate::db::rbac::Permission;
use crate::db::requests::{ModRequest, ModRequestView, RequestStatus, VoteComment};
use crate::web::auth::{require_auth, require_permission, SessionUser};
use crate::web::csrf;
use crate::web::error::WebError;
use crate::web::handlers::common::fika_compat_to_string;
use crate::web::state::AppState;

/// A user-facing error whose message is safe to render in HTML responses.
///
/// Wrapping intentional validation messages in this type lets the error-mapping
/// code distinguish them from unexpected DB/IO errors that must NOT be shown
/// to the user.
#[derive(Debug)]
struct UserFacingError(String);

impl std::fmt::Display for UserFacingError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for UserFacingError {}

#[allow(unused_imports)]
mod filters {
    pub use crate::web::template_filters::*;
}

// -- Query / Form structs --

#[derive(serde::Deserialize)]
pub struct SearchQuery {
    pub q: Option<String>,
}

#[derive(serde::Deserialize)]
pub struct CreateRequestForm {
    pub forge_mod_id: i64,
    pub reason: Option<String>,
    pub csrf_token: String,
}

#[derive(serde::Deserialize)]
pub struct VoteForm {
    pub upvote: String,
    pub comment: Option<String>,
    pub csrf_token: String,
}

#[derive(serde::Deserialize)]
pub struct ResolveForm {
    pub action: String,
    pub comment: Option<String>,
    pub csrf_token: String,
}

// -- Templates --

#[derive(Template)]
#[template(path = "mods/partials/requests.html")]
struct RequestsTabTemplate {
    workbench_html: String,
    csrf_token: String,
}

#[derive(Template)]
#[template(path = "mods/request_result.html")]
struct RequestResultTemplate {
    requests_html: String,
}

#[derive(Template)]
#[template(path = "mods/partials/search_results.html")]
struct SearchResultsTemplate {
    search: super::common::ForgeSearch,
}

struct RequestFeedback {
    request_id: Option<i64>,
    message: String,
    failed: bool,
}

impl RequestFeedback {
    fn outcome(request_id: i64, result: Result<String, StageProblem>) -> Self {
        match result {
            Ok(message) => Self {
                request_id: Some(request_id),
                message: format!("Request #{request_id}: {message}"),
                failed: false,
            },
            Err(problem) => Self {
                request_id: Some(request_id),
                message: format!("Request #{request_id}: {}", problem.message),
                failed: true,
            },
        }
    }
}

#[derive(Template)]
#[template(path = "mods/partials/vote_comments.html")]
struct VoteCommentsTemplate {
    comments: Vec<VoteComment>,
}

#[derive(Template)]
#[template(path = "mods/partials/request_history.html")]
struct RequestHistoryTemplate {
    entries: Vec<crate::db::requests::RequestStatusLog>,
}

#[derive(serde::Deserialize)]
pub struct TabQuery {
    pub status: String,
}

#[derive(Template)]
#[template(path = "mods/partials/request_workbench.html")]
struct RequestWorkbenchTemplate {
    user: SessionUser,
    requests: Vec<ModRequestView>,
    status: String,
    csrf_token: String,
    pending_count: usize,
    approved_count: usize,
    queued_count: usize,
    completed_count: usize,
    library_suffix: String,
    refresh_create_token: bool,
    refresh_logout_token: bool,
    messages: Vec<RequestFeedback>,
}

// -- Helpers --

fn request_tab(status: &str) -> &str {
    match status {
        "pending" | "approved" | "queued" => status,
        _ => "completed",
    }
}

fn selected_phase(status: Option<&str>) -> &str {
    match status {
        Some(phase @ ("pending" | "approved" | "queued" | "completed")) => phase,
        _ => "pending",
    }
}

fn library_context(req: &HttpRequest) -> String {
    req.headers()
        .get("HX-Current-URL")
        .and_then(|url| reqwest::Url::parse(url.to_str().ok()?).ok())
        .filter(|url| url.path() == "/quma/mods")
        .and_then(|url| web::Query::<super::mods::ModListQuery>::from_query(url.query()?).ok())
        .map(|query| query.library_suffix())
        .unwrap_or_default()
}

impl RequestWorkbenchTemplate {
    fn new(
        user: SessionUser,
        csrf_token: String,
        all: Vec<ModRequestView>,
        status: &str,
        messages: Vec<RequestFeedback>,
    ) -> Self {
        let mut counts = [0; 4];
        for view in &all {
            counts[match view.request.status.as_str() {
                "pending" => 0,
                "approved" => 1,
                "queued" => 2,
                _ => 3,
            }] += 1;
        }
        Self {
            user,
            csrf_token,
            status: status.into(),
            messages,
            requests: all
                .into_iter()
                .filter(|r| request_tab(&r.request.status) == status)
                .collect(),
            pending_count: counts[0],
            approved_count: counts[1],
            queued_count: counts[2],
            completed_count: counts[3],
            library_suffix: String::new(),
            refresh_create_token: false,
            refresh_logout_token: false,
        }
    }
}

async fn request_response(
    state: &Data<AppState>,
    req: &HttpRequest,
    session: &Session,
    user: SessionUser,
    status: &str,
    messages: Vec<RequestFeedback>,
    include_form: bool,
) -> actix_web::Result<HttpResponse> {
    // HX selects a representation only; authorization and CSRF always ran first.
    let enhanced = req
        .headers()
        .get("HX-Request")
        .and_then(|v| v.to_str().ok())
        == Some("true");
    if !enhanced && messages.len() <= 1 && messages.iter().all(|m| m.message.len() <= 1024) {
        use crate::web::flash::{set_flash, FlashType};
        let failed = messages.iter().any(|m| m.failed);
        let message = messages
            .iter()
            .map(|m| m.message.as_str())
            .collect::<Vec<_>>()
            .join(" · ");
        set_flash(
            session,
            &message,
            if failed {
                FlashType::Warning
            } else {
                FlashType::Success
            },
        );
        return Ok(HttpResponse::SeeOther()
            .insert_header((
                "Location",
                format!("/quma/mods?tab=requests&request_status={status}"),
            ))
            .finish());
    }
    let db = state.db.clone();
    let user_id = user.user_id;
    let all = web::block(move || db.lock().list_mod_requests(None, user_id))
        .await
        .map_err(WebError::from)?
        .map_err(WebError::from)?;
    let csrf_token = csrf::get_or_create_token(session);
    let mut workbench =
        RequestWorkbenchTemplate::new(user, csrf_token.clone(), all, status, messages);
    workbench.library_suffix = library_context(req);
    workbench.refresh_create_token = enhanced && !include_form;
    workbench.refresh_logout_token = enhanced;
    let html = workbench.render().map_err(WebError::from)?;
    let html = if include_form || !enhanced {
        RequestsTabTemplate {
            workbench_html: html,
            csrf_token,
        }
        .render()
        .map_err(WebError::from)?
    } else {
        html
    };
    // Large or multi-item native results belong in the page, not an unbounded cookie flash.
    if !enhanced {
        return Ok(HttpResponse::Ok()
            .content_type("text/html; charset=utf-8")
            .body(
                RequestResultTemplate {
                    requests_html: html,
                }
                .render()
                .map_err(WebError::from)?,
            ));
    }
    Ok(HttpResponse::Ok()
        .content_type("text/html; charset=utf-8")
        .insert_header((
            "HX-Retarget",
            if include_form {
                "#mods-tab-content"
            } else {
                "#request-workbench"
            },
        ))
        .insert_header((
            "HX-Reswap",
            if include_form {
                "innerHTML"
            } else {
                "outerHTML"
            },
        ))
        .body(html))
}

fn strip_html_tags(html: &str) -> String {
    static RE: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| regex::Regex::new(r"<[^>]+>").expect("valid regex"));
    RE.replace_all(html, "").trim().to_string()
}

fn is_cache_stale(forge_cached_at: &str, ttl_secs: u64) -> bool {
    use chrono::{NaiveDateTime, Utc};
    let cached = NaiveDateTime::parse_from_str(forge_cached_at, "%Y-%m-%d %H:%M:%S")
        .map(|dt| dt.and_utc())
        .or_else(|_| {
            chrono::DateTime::parse_from_rfc3339(forge_cached_at).map(|dt| dt.with_timezone(&Utc))
        });
    match cached {
        Ok(dt) => {
            let age = Utc::now().signed_duration_since(dt);
            age.num_seconds() > ttl_secs as i64
        }
        Err(_) => {
            tracing::warn!(
                forge_cached_at,
                "failed to parse cache timestamp, treating as stale"
            );
            true
        }
    }
}

struct StageProblem {
    kind: &'static str,
    message: String,
}

impl StageProblem {
    fn new(kind: &'static str, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
        }
    }
}

async fn trigger_install_for_request(
    state: &Data<AppState>,
    request: &ModRequest,
    user: &SessionUser,
    approve: bool,
    comment: Option<String>,
) -> Result<String, StageProblem> {
    let result = prepare_request_install(state, request, user, approve, comment).await;
    if let Err(failure) = &result {
        let kind = failure.kind;
        let db = state.db.clone();
        let (id, status, pin) = (
            request.id,
            request.status.clone(),
            request.target_version_id,
        );
        web::block(move || db.lock().conn().execute(
            "UPDATE mod_requests SET stage_failed=1,stage_failure_kind=?4 WHERE id=?1 AND status=?2 AND target_version_id IS ?3",
            rusqlite::params![id,status,pin,kind],
        )).await.map_err(|_| StageProblem::new("prepare", "Staging failed; could not persist retry status."))?
            .map_err(|_| StageProblem::new("prepare", "Staging failed; could not persist retry status."))?;
    }
    result
}

async fn prepare_request_install(
    state: &Data<AppState>,
    request: &ModRequest,
    user: &SessionUser,
    approve: bool,
    comment: Option<String>,
) -> Result<String, StageProblem> {
    let versions = state
        .forge
        .get_versions(request.forge_mod_id, Some(&state.spt_info.spt_version))
        .await
        .map_err(|e| {
            tracing::warn!(err = %e, "failed to fetch request target");
            StageProblem::new(
                "fetch",
                "Could not fetch a compatible target. Retry staging later.",
            )
        })?;
    let version = if let Some(pin) = request.target_version_id {
        versions.iter().find(|v| v.id == pin)
    } else {
        versions.iter().max_by_key(|v| v.id)
    }
    .ok_or_else(|| StageProblem::new("fetch", "No compatible pinned target is available. Request unchanged; refresh the target before retrying."))?;
    let result = crate::queue::stage_request_mod(
        &state.forge,
        &state.db,
        &state.dirs,
        &crate::queue::StageRequest {
            forge_mod_id: request.forge_mod_id,
            version_id: version.id,
            mod_name: &request.mod_name,
            slug: request.mod_slug.as_deref(),
            queued_by: Some(&user.username),
            metadata: None,
        },
        crate::queue::stage::RequestLink {
            request_id: request.id,
            resolver_id: user.user_id,
            approve,
            comment,
        },
        version,
    )
    .await;
    let target = format!(
        "{} · v{} (version {})",
        request.mod_name, version.version, version.id
    );
    match result {
        Ok(receipt) => {
            tracing::info!(request_id = request.id, roots = ?receipt.roots, linked = receipt.linked, inserted = receipt.inserted, "request target admitted");
            let outcome = match receipt.target_state {
                crate::queue::stage::TargetState::AlreadyInstalled => {
                    "Requested target already installed."
                }
                crate::queue::stage::TargetState::AwaitingInstallation => {
                    "Approved · awaiting installation."
                }
            };
            let warning = if version.fika_compatibility
                == Some(crate::forge::models::FikaCompat::Incompatible)
            {
                " Warning: this target is marked incompatible with Fika."
            } else {
                ""
            };
            Ok(format!("{target}: {outcome}{warning}"))
        }
        Err(error) => {
            tracing::warn!(request_id = request.id, err = %error, "request staging failed");
            // Persist/render only bounded categories, never raw private evidence.
            let (kind, message) = match error.downcast_ref::<crate::queue::stage::StageFailure>() {
                Some(crate::queue::stage::StageFailure::InstalledMismatch) => ("installed_mismatch", "Another version is installed; an explicit update is required. Request unchanged."),
                Some(crate::queue::stage::StageFailure::Preparation) => ("prepare", "Staging failed: could not fetch or verify the target. Retry staging; ask a queue manager if the problem persists."),
                None | Some(crate::queue::stage::StageFailure::Conflict) => ("conflict", "Staging failed: conflicting work or a changed request prevents admission. Ask a queue manager to review before retrying."),
            };
            Err(StageProblem::new(kind, format!("{target}: {message}")))
        }
    }
}

// -- Handlers --

pub async fn requests_tab(
    state: Data<AppState>,
    req: HttpRequest,
    session: Session,
) -> actix_web::Result<Html> {
    let user = require_auth(&req)?;
    Ok(Html::new(
        render_requests_tab(&state, user, &session, None, "").await?,
    ))
}

pub(super) async fn render_requests_tab(
    state: &Data<AppState>,
    user: SessionUser,
    session: &Session,
    phase: Option<&str>,
    library_suffix: &str,
) -> actix_web::Result<String> {
    let csrf_token = csrf::get_or_create_token(session);

    let db = state.db.clone();
    let user_id = user.user_id;
    let all_requests = web::block(move || {
        let db = db.lock();
        db.list_mod_requests(None, user_id)
    })
    .await
    .map_err(WebError::from)?
    .map_err(WebError::from)?;

    // Spawn background cache refresh for stale entries (capped to avoid
    // unbounded concurrent Forge API requests; remaining entries refresh
    // on subsequent page loads).
    const MAX_BACKGROUND_REFRESHES: usize = 3;
    if let Some(ttl) = state.config().forge_cache_ttl.filter(|&t| t > 0) {
        let mut refresh_count = 0usize;
        for rv in &all_requests {
            if refresh_count >= MAX_BACKGROUND_REFRESHES {
                break;
            }
            if is_cache_stale(&rv.request.forge_cached_at, ttl) {
                refresh_count += 1;
                let db = state.db.clone();
                let forge = state.forge.clone();
                let request_id = rv.request.id;
                let forge_mod_id = rv.request.forge_mod_id;
                tokio::spawn(async move {
                    match forge.get_mod(forge_mod_id, false).await {
                        Ok(m) => {
                            let fc = fika_compat_to_string(&m.fika_compatibility);
                            let clean_desc = m.description.as_deref().map(strip_html_tags);
                            let _ = web::block(move || {
                                let db = db.lock();
                                db.update_mod_request_cache(
                                    request_id,
                                    &m.name,
                                    m.slug.as_deref(),
                                    clean_desc.as_deref(),
                                    &fc,
                                )
                            })
                            .await;
                        }
                        Err(e) => {
                            tracing::warn!(
                                forge_mod_id,
                                err = %e,
                                "failed to refresh Forge cache for mod request"
                            );
                        }
                    }
                });
            }
        }
    }

    let mut workbench = RequestWorkbenchTemplate::new(
        user,
        csrf_token.clone(),
        all_requests,
        selected_phase(phase),
        vec![],
    );
    workbench.library_suffix = library_suffix.to_owned();
    let workbench_html = workbench.render().map_err(WebError::from)?;
    let tmpl = RequestsTabTemplate {
        workbench_html,
        csrf_token,
    };
    Ok(tmpl.render().map_err(WebError::from)?)
}

pub async fn search_mods(
    state: Data<AppState>,
    req: HttpRequest,
    query: Query<SearchQuery>,
) -> actix_web::Result<Html> {
    let _user = require_auth(&req)?;
    let q = query.q.as_deref().unwrap_or("");

    let search = super::common::forge_search(&state.forge, q).await;
    let tmpl = SearchResultsTemplate { search };
    Ok(Html::new(tmpl.render().map_err(WebError::from)?))
}

pub async fn create_request(
    state: Data<AppState>,
    req: HttpRequest,
    session: Session,
    form: Form<CreateRequestForm>,
) -> actix_web::Result<HttpResponse> {
    let user = require_auth(&req)?;
    if !csrf::validate_token(&session, &form.csrf_token) {
        return Err(WebError::Forbidden.into());
    }

    let forge_mod_id = form.forge_mod_id;
    let user_id = user.user_id;

    // Fetch fresh mod info from Forge (before taking the DB lock)
    let mod_info = state
        .forge
        .get_mod(forge_mod_id, false)
        .await
        .map_err(|_| WebError::BadRequest("Could not verify mod on SPT Forge.".to_string()))?;

    let fc = fika_compat_to_string(&mod_info.fika_compatibility);
    let reason = form
        .reason
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .map(|s| s.to_string());
    let mod_name = mod_info.name.clone();
    let mod_slug = mod_info.slug.clone();
    let mod_desc = mod_info.description.as_deref().map(strip_html_tags);

    // Atomically check installed + pending + insert under a single DB lock
    // to prevent TOCTOU races on duplicate request creation.
    let db = state.db.clone();
    let request_id = web::block(move || {
        let db = db.lock();

        if db.get_mod_by_forge_id(forge_mod_id)?.is_some() {
            return Err(UserFacingError("This mod is already installed.".into()).into());
        }
        if db.has_active_request_for_mod(forge_mod_id)? {
            return Err(
                UserFacingError("An active request for this mod already exists.".into()).into(),
            );
        }

        let id = db.create_mod_request(
            user_id,
            forge_mod_id,
            &mod_name,
            mod_slug.as_deref(),
            mod_desc.as_deref(),
            &fc,
            reason.as_deref(),
        )?;
        Ok(id)
    })
    .await
    .map_err(WebError::from)?
    .map_err(|e: anyhow::Error| {
        if e.downcast_ref::<UserFacingError>().is_some() {
            WebError::BadRequest(e.to_string())
        } else {
            WebError::Internal(e)
        }
    })?;

    request_response(
        &state,
        &req,
        &session,
        user,
        "pending",
        vec![RequestFeedback::outcome(
            request_id,
            Ok("Request submitted.".into()),
        )],
        true,
    )
    .await
}

pub async fn vote(
    state: Data<AppState>,
    req: HttpRequest,
    session: Session,
    path: Path<i64>,
    form: Form<VoteForm>,
) -> actix_web::Result<HttpResponse> {
    let user = require_auth(&req)?;
    if !csrf::validate_token(&session, &form.csrf_token) {
        return Err(WebError::Forbidden.into());
    }

    let request_id = path.into_inner();
    let upvote = form.upvote == "true";
    let comment = form.comment.as_deref().filter(|s| !s.trim().is_empty());

    // Check request exists and is pending
    let db = state.db.clone();
    let request = web::block({
        let db = db.clone();
        move || {
            let db = db.lock();
            db.get_mod_request(request_id)
        }
    })
    .await
    .map_err(WebError::from)?
    .map_err(WebError::from)?
    .ok_or(WebError::NotFound)?;

    let status: RequestStatus = request
        .status
        .parse()
        .map_err(|e: String| WebError::Internal(anyhow::anyhow!(e)))?;
    if status != RequestStatus::Pending {
        return Err(WebError::BadRequest(
            "Voting is only allowed on pending requests.".to_string(),
        )
        .into());
    }

    // Check if user already voted the same way (toggle off)
    let db = state.db.clone();
    let user_id = user.user_id;
    let existing_vote = web::block({
        let db = db.clone();
        move || {
            let db = db.lock();
            db.get_vote(request_id, user_id)
        }
    })
    .await
    .map_err(WebError::from)?
    .map_err(WebError::from)?;

    let db = state.db.clone();
    if let Some(existing) = existing_vote {
        if existing.upvote == upvote {
            // Toggle off — remove vote
            web::block(move || {
                let db = db.lock();
                db.delete_vote(request_id, user_id)
            })
            .await
            .map_err(WebError::from)?
            .map_err(WebError::from)?;
        } else {
            // Change vote direction
            let comment_owned = comment.map(|s| s.to_string());
            web::block(move || {
                let db = db.lock();
                db.upsert_vote(request_id, user_id, upvote, comment_owned.as_deref())
            })
            .await
            .map_err(WebError::from)?
            .map_err(WebError::from)?;
        }
    } else {
        // New vote
        let comment_owned = comment.map(|s| s.to_string());
        web::block(move || {
            let db = db.lock();
            db.upsert_vote(request_id, user_id, upvote, comment_owned.as_deref())
        })
        .await
        .map_err(WebError::from)?
        .map_err(WebError::from)?;
    }

    request_response(
        &state,
        &req,
        &session,
        user,
        "pending",
        vec![RequestFeedback::outcome(
            request_id,
            Ok("Vote updated.".into()),
        )],
        false,
    )
    .await
}

pub async fn vote_comments(
    state: Data<AppState>,
    req: HttpRequest,
    path: Path<i64>,
) -> actix_web::Result<Html> {
    let _user = require_auth(&req)?;
    let request_id = path.into_inner();

    let db = state.db.clone();
    let comments = web::block(move || {
        let db = db.lock();
        db.list_vote_comments(request_id)
    })
    .await
    .map_err(WebError::from)?
    .map_err(WebError::from)?;

    let tmpl = VoteCommentsTemplate { comments };
    Ok(Html::new(tmpl.render().map_err(WebError::from)?))
}

pub async fn resolve_request(
    state: Data<AppState>,
    req: HttpRequest,
    session: Session,
    path: Path<i64>,
    form: Form<ResolveForm>,
) -> actix_web::Result<HttpResponse> {
    let user = require_auth(&req)?;
    require_permission(&user, Permission::RequestsResolve)?;
    if !csrf::validate_token(&session, &form.csrf_token) {
        return Err(WebError::Forbidden.into());
    }

    let request_id = path.into_inner();
    let action = form.action.as_str();
    if action != "approve" && action != "reject" {
        return Err(WebError::BadRequest("Invalid action.".to_string()).into());
    }

    let comment = form
        .comment
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .map(str::to_owned);
    if action == "approve" {
        require_permission(&user, Permission::ModsInstall)?;
    }
    let request = {
        let db = state.db.clone();
        web::block(move || db.lock().get_mod_request(request_id))
            .await
            .map_err(WebError::from)?
            .map_err(WebError::from)?
            .ok_or(WebError::NotFound)?
    };
    let origin_tab = request_tab(&request.status).to_owned();
    let outcome = if action == "approve" {
        if request.status != "pending" {
            return Err(
                WebError::BadRequest("Only pending requests can be approved.".into()).into(),
            );
        }
        trigger_install_for_request(&state, &request, &user, true, comment).await
    } else {
        let expected = match request.status.as_str() {
            "pending" => RequestStatus::Pending,
            "approved" => RequestStatus::Approved,
            _ => {
                return Err(
                    WebError::BadRequest("Unstage queued work before deciding it.".into()).into(),
                )
            }
        };
        let db = state.db.clone();
        let resolved_by = user.user_id;
        let transitioned = web::block(move || {
            let db = db.lock();
            let tx = db.conn().unchecked_transaction()?;
            let changed = db.transition_request_status(
                request_id,
                &[expected],
                RequestStatus::Rejected,
                Some(resolved_by),
                comment.as_deref(),
            )?;
            if changed {
                db.set_request_resolver(request_id, resolved_by, comment.as_deref())?;
            }
            tx.commit()?;
            Ok::<_, rusqlite::Error>(changed)
        })
        .await
        .map_err(WebError::from)?
        .map_err(WebError::from)?;
        if !transitioned {
            return Err(
                WebError::BadRequest("Request status changed; refresh first.".into()).into(),
            );
        }
        Ok(format!("{}: request rejected.", request.mod_name))
    };
    request_response(
        &state,
        &req,
        &session,
        user,
        &origin_tab,
        vec![RequestFeedback::outcome(request_id, outcome)],
        false,
    )
    .await
}

pub async fn install_from_request(
    state: Data<AppState>,
    req: HttpRequest,
    session: Session,
    path: Path<i64>,
    form: Form<csrf::CsrfForm>,
) -> actix_web::Result<HttpResponse> {
    let user = require_auth(&req)?;
    require_permission(&user, Permission::ModsInstall)?;
    if !csrf::validate_token(&session, &form.csrf_token) {
        return Err(WebError::Forbidden.into());
    }

    let request_id = path.into_inner();
    let db = state.db.clone();
    let request = web::block({
        let db = db.clone();
        move || {
            let db = db.lock();
            db.get_mod_request(request_id)
        }
    })
    .await
    .map_err(WebError::from)?
    .map_err(WebError::from)?
    .ok_or(WebError::NotFound)?;

    let current: RequestStatus = request
        .status
        .parse()
        .map_err(|e: String| WebError::Internal(anyhow::anyhow!(e)))?;
    if current != RequestStatus::Approved {
        return Err(
            WebError::BadRequest("Only approved requests can be installed.".to_string()).into(),
        );
    }

    let outcome = trigger_install_for_request(&state, &request, &user, false, None).await;
    request_response(
        &state,
        &req,
        &session,
        user,
        "approved",
        vec![RequestFeedback::outcome(request_id, outcome)],
        false,
    )
    .await
}

pub async fn install_all_approved(
    state: Data<AppState>,
    req: HttpRequest,
    session: Session,
    form: Form<csrf::CsrfForm>,
) -> actix_web::Result<HttpResponse> {
    let user = require_auth(&req)?;
    require_permission(&user, Permission::ModsInstall)?;
    if !csrf::validate_token(&session, &form.csrf_token) {
        return Err(WebError::Forbidden.into());
    }

    let db = state.db.clone();
    let request_ids = web::block({
        let db = db.clone();
        move || {
            let db = db.lock();
            db.list_approved_request_ids()
        }
    })
    .await
    .map_err(WebError::from)?
    .map_err(WebError::from)?;

    let mut messages = Vec::new();
    for rid in &request_ids {
        let request = web::block({
            let db = db.clone();
            let rid = *rid;
            move || {
                let db = db.lock();
                db.get_mod_request(rid)
            }
        })
        .await
        .map_err(WebError::from)?
        .map_err(WebError::from)?;

        let outcome = if let Some(request) = request {
            trigger_install_for_request(&state, &request, &user, false, None).await
        } else {
            Err(StageProblem::new(
                "conflict",
                "Request disappeared; refresh the list.",
            ))
        };
        messages.push(RequestFeedback::outcome(*rid, outcome));
    }
    if request_ids.is_empty() {
        messages.push(RequestFeedback {
            request_id: None,
            message: "No approved requests to stage.".into(),
            failed: false,
        });
    }
    request_response(&state, &req, &session, user, "approved", messages, false).await
}

pub async fn reopen_request(
    state: Data<AppState>,
    req: HttpRequest,
    session: Session,
    path: Path<i64>,
    form: Form<csrf::CsrfForm>,
) -> actix_web::Result<HttpResponse> {
    let user = require_auth(&req)?;
    require_permission(&user, Permission::RequestsResolve)?;
    if !csrf::validate_token(&session, &form.csrf_token) {
        return Err(WebError::Forbidden.into());
    }

    let request_id = path.into_inner();
    let user_id = user.user_id;

    let transitioned = web::block({
        let db = state.db.clone();
        move || {
            let db = db.lock();
            db.transition_request_status(
                request_id,
                &[RequestStatus::Rejected],
                RequestStatus::Pending,
                Some(user_id),
                Some("Reopened"),
            )
        }
    })
    .await
    .map_err(WebError::from)?
    .map_err(WebError::from)?;

    if !transitioned {
        return Err(
            WebError::BadRequest("Only rejected requests can be reopened.".to_string()).into(),
        );
    }

    request_response(
        &state,
        &req,
        &session,
        user,
        "completed",
        vec![RequestFeedback::outcome(
            request_id,
            Ok("Request reopened; it is now in Pending.".into()),
        )],
        false,
    )
    .await
}

pub async fn request_history(
    state: Data<AppState>,
    req: HttpRequest,
    path: Path<i64>,
) -> actix_web::Result<Html> {
    let _user = require_auth(&req)?;
    let request_id = path.into_inner();

    let db = state.db.clone();
    let entries = web::block(move || {
        let db = db.lock();
        db.get_request_status_log(request_id)
    })
    .await
    .map_err(WebError::from)?
    .map_err(WebError::from)?;

    let tmpl = RequestHistoryTemplate { entries };
    Ok(Html::new(tmpl.render().map_err(WebError::from)?))
}

pub async fn request_tab_body(
    state: Data<AppState>,
    req: HttpRequest,
    session: Session,
    query: Query<TabQuery>,
) -> actix_web::Result<Html> {
    let user = require_auth(&req)?;
    let csrf_token = csrf::get_or_create_token(&session);
    let user_id = user.user_id;
    if !matches!(
        query.status.as_str(),
        "pending" | "approved" | "queued" | "completed"
    ) {
        return Err(WebError::BadRequest("Unknown request tab.".into()).into());
    }
    let db = state.db.clone();
    let requests = web::block(move || db.lock().list_mod_requests(None, user_id))
        .await
        .map_err(WebError::from)?
        .map_err(WebError::from)?;
    let mut tmpl = RequestWorkbenchTemplate::new(user, csrf_token, requests, &query.status, vec![]);
    tmpl.library_suffix = library_context(&req);
    tmpl.refresh_create_token = true;
    tmpl.refresh_logout_token = true;
    Ok(Html::new(tmpl.render().map_err(WebError::from)?))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn cache_stale_old_datetime() {
        assert!(is_cache_stale("2020-01-01 00:00:00", 86400));
    }

    #[test]
    fn cache_stale_recent_datetime() {
        let now = chrono::Utc::now().format("%Y-%m-%d %H:%M:%S").to_string();
        assert!(!is_cache_stale(&now, 86400));
    }

    #[test]
    fn cache_stale_rfc3339_format() {
        assert!(is_cache_stale("2020-01-01T00:00:00+00:00", 86400));
    }

    #[test]
    fn strip_html_tags_removes_tags() {
        assert_eq!(strip_html_tags("<p>Hello <b>world</b></p>"), "Hello world");
    }

    #[test]
    fn strip_html_tags_handles_nested_html() {
        assert_eq!(
            strip_html_tags("<div><p>Fika is a <a href=\"#\">cooperative</a> mod</p></div>"),
            "Fika is a cooperative mod"
        );
    }

    #[test]
    fn strip_html_tags_preserves_plain_text() {
        assert_eq!(strip_html_tags("no html here"), "no html here");
    }

    #[test]
    fn strip_html_tags_handles_empty() {
        assert_eq!(strip_html_tags(""), "");
    }
}
