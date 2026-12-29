use std::sync::Arc;

use actix_session::Session;
use actix_web::web::{self, Data, Form, Html, Path};
use actix_web::{HttpRequest, HttpResponse};
use askama::Template;

use crate::db::rbac::Permission;
use crate::queue::review::{
    apply_selection_with_prepared, review, ApplyContext, ApplyReport, ApplySelection, ReviewBatch,
    ReviewScope,
};
use crate::web::auth::{require_auth, require_permission, SessionUser};
use crate::web::error::WebError;
use crate::web::flash::{set_flash, FlashType};
use crate::web::state::AppState;

const STAGED_REVIEW_URL: &str = "/quma/mods?tab=staged";

#[derive(Template)]
#[template(path = "partials/queue_content.html")]
struct QueueContentPartialTemplate {
    user: SessionUser,
    batches: Vec<ReviewBatch>,
    csrf_token: String,
    disabled_reason: Option<String>,
    outcomes: Vec<crate::db::queue_claims::QueueOutcome>,
    actors: std::collections::HashMap<i64, String>,
}

pub async fn queue_content_partial(
    state: Data<AppState>,
    req: HttpRequest,
    session: Session,
) -> actix_web::Result<Html> {
    let user = require_auth(&req)?;
    Ok(Html::new(
        render_queue_content(&state, user, &session).await?,
    ))
}

pub(super) async fn render_queue_content(
    state: &Data<AppState>,
    user: SessionUser,
    session: &Session,
) -> actix_web::Result<String> {
    require_permission(&user, Permission::QueueManage)?;
    let csrf_token = crate::web::csrf::get_or_create_token(session);
    let db = state.db.clone();
    let (batches, outcomes, actors) = web::block(move || {
        let db = db.lock();
        let mut stmt = db.conn().prepare(
            "SELECT id,coalesce(queued_by,'Unknown legacy actor') FROM pending_operations",
        )?;
        let actors = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<std::collections::HashMap<i64, String>>>()?;
        Ok::<_, anyhow::Error>((
            vec![
                review(&db, ReviewScope::Protected)?,
                review(&db, ReviewScope::Automatic)?,
            ],
            db.recent_queue_outcomes()?,
            actors,
        ))
    })
    .await
    .map_err(WebError::from)?
    .map_err(WebError::from)?;

    let disabled_reason = if batches.iter().any(ReviewBatch::has_executable_items) {
        reviewed_disabled_reason(state).await
    } else {
        None
    };
    let tmpl = QueueContentPartialTemplate {
        user,
        batches,
        csrf_token,
        disabled_reason,
        outcomes,
        actors,
    };
    Ok(tmpl.render().map_err(WebError::from)?)
}

async fn cancel_op_inner(
    state: &Data<AppState>,
    session: &Session,
    user: &SessionUser,
    op_id: i64,
    intended_request: Option<i64>,
    flash_msg: &str,
) -> actix_web::Result<HttpResponse> {
    let db = state.db.clone();

    let reject_by = intended_request.map(|request| (user.user_id, request));
    let (_op, cancelled) = web::block(move || {
        let db = db.lock();
        if reject_by.is_some() {
            db.cancel_pending_tree_decision(op_id, reject_by)
        } else {
            db.cancel_pending_tree(op_id)
        }
    })
    .await
    .map_err(WebError::from)?
    .map_err(|error| match &error {
        rusqlite::Error::SqliteFailure(code, _)
            if code.code == rusqlite::ErrorCode::ConstraintViolation =>
        {
            actix_web::error::ErrorConflict(format!(
                "Unstage conflict: {error}. Refresh; owned work requires reconciliation."
            ))
        }
        _ => WebError::from(error).into(),
    })?;

    let final_flash = if cancelled.is_empty() {
        flash_msg.to_string()
    } else {
        format!("{} (+ {} dep(s) cancelled)", flash_msg, cancelled.len())
    };

    set_flash(session, &final_flash, FlashType::Success);
    crate::web::csrf::get_or_create_token(session);
    Ok(HttpResponse::SeeOther()
        .insert_header(("Location", STAGED_REVIEW_URL))
        .finish())
}

pub async fn cancel_op(
    state: Data<AppState>,
    path: Path<i64>,
    req: HttpRequest,
    session: Session,
    form: Form<crate::web::csrf::CsrfForm>,
) -> actix_web::Result<HttpResponse> {
    let user = require_auth(&req)?;
    require_permission(&user, Permission::QueueManage)?;
    if !crate::web::csrf::validate_token(&session, &form.csrf_token) {
        return Err(WebError::Forbidden.into());
    }
    cancel_op_inner(
        &state,
        &session,
        &user,
        path.into_inner(),
        None,
        "Unstaged · linked requests need review",
    )
    .await
}

#[derive(serde::Deserialize)]
pub struct CancelRejectForm {
    csrf_token: String,
    request_id: Option<i64>,
}

pub async fn cancel_and_reject_op(
    state: Data<AppState>,
    path: Path<i64>,
    req: HttpRequest,
    session: Session,
    form: Form<CancelRejectForm>,
) -> actix_web::Result<HttpResponse> {
    let user = require_auth(&req)?;
    require_permission(&user, Permission::QueueManage)?;
    require_permission(&user, Permission::RequestsResolve)?;
    if !crate::web::csrf::validate_token(&session, &form.csrf_token) {
        return Err(WebError::Forbidden.into());
    }
    cancel_op_inner(
        &state,
        &session,
        &user,
        path.into_inner(),
        Some(form.request_id.ok_or_else(|| {
            WebError::BadRequest(
                "Confirm one explicit request; otherwise use ordinary Unstage.".into(),
            )
        })?),
        "Operation cancelled and request rejected",
    )
    .await
}

#[derive(serde::Deserialize)]
pub struct ApplyForm {
    #[serde(default)]
    csrf_token: String,
    scope: Option<String>,
    digest: Option<String>,
}

async fn reviewed_disabled_reason(state: &AppState) -> Option<String> {
    let config = state.config.read().clone();
    let Some(container) = config
        .server_container
        .as_deref()
        .filter(|name| !name.is_empty())
    else {
        return Some("No managed server is configured.".into());
    };
    let Some(manager) = state.container_mgr.as_deref() else {
        return Some("Podman is unavailable, so the server cannot be confirmed stopped.".into());
    };
    let _guard = match crate::server_transition::acquire(&state.dirs).await {
        Ok(guard) => guard,
        Err(error) => {
            tracing::debug!(error = %error, "Could not acquire server transition for staged review");
            return Some("Could not check the server safely. Wait for other server operations to finish and refresh.".into());
        }
    };
    match manager.inspect(container).await {
        Ok(info)
            if info.state.as_ref().is_some_and(|s| {
                s.running != Some(true)
                    && matches!(
                        s.status.as_ref().map(|s| s.as_ref()),
                        Some("exited" | "created" | "dead")
                    )
            }) =>
        {
            None
        }
        Ok(info) if info.state.as_ref().is_some_and(|s| s.running == Some(true)) => {
            Some("The managed server is running. Stop it and refresh this review.".into())
        }
        Ok(_) => {
            Some("The managed server is not confirmed stopped. Check its state and refresh.".into())
        }
        Err(error) => {
            tracing::debug!(error = %error, "Could not inspect managed server for staged review");
            Some("Could not inspect the managed server. Check Podman and refresh.".into())
        }
    }
}

#[derive(Template)]
#[template(path = "mods/apply_conflict.html")]
struct ApplyConflictTemplate<'a> {
    message: &'a str,
}

fn apply_conflict(req: &HttpRequest, message: &str) -> actix_web::Result<HttpResponse> {
    let browser = !req.headers().contains_key("HX-Request")
        && req
            .headers()
            .get("Accept")
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| {
                value.contains("text/html") && !value.contains("application/json")
            });
    let mut response = HttpResponse::Conflict();
    if !browser {
        return Ok(response.body(message.to_owned()));
    }
    let html = ApplyConflictTemplate { message }
        .render()
        .map_err(WebError::from)?;
    Ok(response
        .insert_header(("Cache-Control", "no-store"))
        .content_type("text/html; charset=utf-8")
        .body(html))
}

pub async fn apply_queue(
    state: Data<AppState>,
    req: HttpRequest,
    session: Session,
    form: Form<ApplyForm>,
) -> actix_web::Result<HttpResponse> {
    let user = require_auth(&req)?;
    require_permission(&user, Permission::QueueManage)?;
    if !crate::web::csrf::validate_token(&session, &form.csrf_token) {
        return Err(WebError::Forbidden.into());
    }
    let scope = match form.scope.as_deref() {
        Some("protected") => ReviewScope::Protected,
        Some("automatic") => ReviewScope::Automatic,
        _ => {
            return apply_conflict(
                &req,
                "Missing or invalid review scope. Refresh and confirm again.",
            );
        }
    };
    let Some(digest) = form
        .digest
        .as_deref()
        .filter(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()))
    else {
        return apply_conflict(
            &req,
            "Missing or invalid review digest. Refresh and confirm again.",
        );
    };
    let guard = match crate::server_transition::acquire(&state.dirs).await {
        Ok(guard) => guard,
        Err(error) => {
            return apply_conflict(
                &req,
                &format!("Apply unavailable: {error:#}. Refresh before confirming."),
            );
        }
    };
    let db = state.db.clone();
    let clean =
        web::block(move || crate::server_transition::preflight_clean_publication(&db.lock()))
            .await
            .map_err(WebError::from)?;
    if let Err(error) = clean {
        return apply_conflict(
            &req,
            &format!("Apply unavailable: {error:#}. Resolve publication before confirming."),
        );
    }
    let config = state.config.read().clone();
    let ctx = ApplyContext {
        config: &config,
        dirs: &state.dirs,
        forge: &state.forge,
        container_mgr: state.container_mgr.as_deref(),
        svm: Some(&state.svm),
        db: state.db.clone(),
    };
    let report = match execute_with_progress(
        &state,
        &ctx,
        guard,
        ApplySelection::Confirmed {
            scope,
            digest: digest.to_owned(),
        },
    )
    .await
    {
        Ok(report) => report,
        Err(error) => {
            return apply_conflict(
                &req,
                &format!("Apply rejected: {error:#}. Refresh and make a fresh decision."),
            );
        }
    };
    let message = format!("{} applied, {} failed, {} blocked, {} uncertain. Durable item outcomes are shown in the queue.",
        report.applied.len(), report.failed.len(), report.blocked.len(), report.uncertain.len());
    let failed = !report.failed.is_empty() || !report.uncertain.is_empty();
    set_flash(
        &session,
        &message,
        if failed {
            FlashType::Error
        } else {
            FlashType::Success
        },
    );
    // The redirected page can overlap an SSE-triggered review GET. Both must
    // start with the same current token, rather than mint competing tokens.
    crate::web::csrf::get_or_create_token(&session);
    if req.headers().contains_key("HX-Request") {
        return Ok(HttpResponse::Ok()
            .insert_header(("HX-Redirect", STAGED_REVIEW_URL))
            .body(message));
    }
    Ok(HttpResponse::SeeOther()
        .insert_header(("Location", STAGED_REVIEW_URL))
        .finish())
}

#[derive(Debug)]
pub(super) struct QueueApplyFailures(String);

impl std::fmt::Display for QueueApplyFailures {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}
impl std::error::Error for QueueApplyFailures {}

/// A batch task starts only once the core has admitted and prepared real work.
/// Rejected confirmations never create progress tasks or invalidate caches.
async fn execute_with_progress(
    state: &AppState,
    ctx: &ApplyContext<'_>,
    guard: Arc<crate::server_transition::TransitionGuard>,
    selection: ApplySelection,
) -> anyhow::Result<ApplyReport> {
    let task_id = Arc::new(parking_lot::Mutex::new(None));
    let started = task_id.clone();
    let tasks = state.tasks.clone();
    let notify = Box::new(move || {
        *started.lock() = Some(tasks.start("Applying", "queued changes", 0));
    });
    let result = apply_selection_with_prepared(ctx, guard, selection, Some(notify)).await;
    if let Ok(report) = &result {
        if !report.applied.is_empty() {
            state.refresh_svm();
            state.regenerate_convoy();
            state.integrity_cache.invalidate();
            state.update_cache.invalidate();
            state.clear_fika_items();
            let _ = state.events.send(crate::web::sse::ServerEvent::ModsChanged);
        }
    }
    let task_id = task_id.lock().take();
    if let Some(id) = task_id {
        match &result {
            Ok(report) => {
                let blockers = report
                    .blocked
                    .iter()
                    .filter(|item| !report.protected_remaining.contains(&item.row_id))
                    .collect::<Vec<_>>();
                let message = report
                    .applied
                    .iter()
                    .chain(&report.failed)
                    .chain(&report.uncertain)
                    .chain(blockers.iter().copied())
                    .map(|item| item.reason.as_str())
                    .collect::<Vec<_>>()
                    .join("; ");
                if report.failed.is_empty() && report.uncertain.is_empty() && blockers.is_empty() {
                    state.tasks.complete(id, message);
                } else {
                    state.tasks.fail(id, message);
                }
            }
            Err(error) => state
                .tasks
                .fail(id, format!("Queue execution failed: {error:#}")),
        }
    }
    result
}

/// Thin lifecycle adapter; shared executor owns selection, claims and mutation.
pub async fn drain_automatic_under_transition(
    state: &AppState,
    guard: Arc<crate::server_transition::TransitionGuard>,
) -> anyhow::Result<usize> {
    let config = state.config.read().clone();
    let ctx = ApplyContext {
        config: &config,
        dirs: &state.dirs,
        forge: &state.forge,
        container_mgr: state.container_mgr.as_deref(),
        svm: Some(&state.svm),
        db: state.db.clone(),
    };
    let report = execute_with_progress(state, &ctx, guard, ApplySelection::AutomaticOnly).await?;
    let failures: Vec<_> = report
        .failed
        .iter()
        .chain(&report.uncertain)
        .chain(
            report
                .blocked
                .iter()
                .filter(|item| !report.protected_remaining.contains(&item.row_id)),
        )
        .map(|item| format!("#{}: {}", item.row_id, item.reason))
        .collect();
    if !failures.is_empty() {
        return Err(QueueApplyFailures(format!(
            "Queue: {} succeeded; {}",
            report.applied.len(),
            failures.join("; ")
        ))
        .into());
    }
    Ok(report.applied.len())
}
