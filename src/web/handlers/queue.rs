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

fn extract_request_id(metadata: Option<&str>) -> Option<i64> {
    metadata
        .and_then(|m| serde_json::from_str::<serde_json::Value>(m).ok())
        .and_then(|v| v.get("request_id")?.as_i64())
}

#[derive(Template)]
#[template(path = "partials/queue_content.html")]
struct QueueContentPartialTemplate {
    user: SessionUser,
    batches: Vec<ReviewBatch>,
    csrf_token: String,
    disabled_reason: Option<String>,
    outcomes: Vec<crate::db::queue_claims::QueueOutcome>,
}

pub async fn queue_content_partial(
    state: Data<AppState>,
    req: HttpRequest,
    session: Session,
) -> actix_web::Result<Html> {
    let user = require_auth(&req)?;
    require_permission(&user, Permission::QueueManage)?;
    let csrf_token = crate::web::csrf::get_or_create_token(&session);
    let db = state.db.clone();
    let (batches, outcomes) = web::block(move || {
        let db = db.lock();
        Ok::<_, anyhow::Error>((
            vec![
                review(&db, ReviewScope::Protected)?,
                review(&db, ReviewScope::Automatic)?,
            ],
            db.recent_queue_outcomes()?,
        ))
    })
    .await
    .map_err(WebError::from)?
    .map_err(WebError::from)?;

    let disabled_reason = if batches
        .iter()
        .any(|batch| batch.items.iter().any(|item| item.blocked_reason.is_none()))
    {
        reviewed_disabled_reason(&state).await
    } else {
        Some("No executable work; review the blocked reasons or unstage obsolete entries.".into())
    };
    let tmpl = QueueContentPartialTemplate {
        user,
        batches,
        csrf_token,
        disabled_reason,
        outcomes,
    };
    Ok(Html::new(tmpl.render().map_err(WebError::from)?))
}

async fn cancel_op_inner(
    state: &Data<AppState>,
    session: &Session,
    user: &SessionUser,
    op_id: i64,
    request_status: Option<crate::db::requests::RequestStatus>,
    flash_msg: &str,
) -> actix_web::Result<HttpResponse> {
    let db = state.db.clone();

    let (op, cancelled) = web::block(move || db.lock().cancel_pending_tree(op_id))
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

    // Save metadata before consuming op
    let metadata = op.as_ref().and_then(|o| o.metadata.clone());

    // Transition linked request if applicable
    if let Some(new_status) = request_status {
        if let Some(request_id) = extract_request_id(metadata.as_deref()) {
            let db = state.db.clone();
            let user_id = user.user_id;
            let comment = flash_msg.to_string();
            let _ = web::block(move || {
                let db = db.lock();
                db.transition_request_status(
                    request_id,
                    &[crate::db::requests::RequestStatus::Queued],
                    new_status,
                    Some(user_id),
                    Some(&comment),
                )
            })
            .await;
        }
    }

    let final_flash = if cancelled.is_empty() {
        flash_msg.to_string()
    } else {
        format!("{} (+ {} dep(s) cancelled)", flash_msg, cancelled.len())
    };

    set_flash(session, &final_flash, FlashType::Success);
    Ok(HttpResponse::SeeOther()
        .insert_header(("Location", "/quma/mods#queue"))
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
        Some(crate::db::requests::RequestStatus::Approved),
        "Operation cancelled",
    )
    .await
}

pub async fn cancel_and_reject_op(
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
        Some(crate::db::requests::RequestStatus::Rejected),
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
        return Some("A configured managed server is required; stop it before confirming.".into());
    };
    let Some(manager) = state.container_mgr.as_deref() else {
        return Some("Podman unavailable; managed server state is unknown.".into());
    };
    let _guard = match crate::server_transition::acquire(&state.dirs).await {
        Ok(guard) => guard,
        Err(error) => return Some(format!("Server operation busy or unavailable: {error:#}")),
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
        Ok(_) => Some("Managed server running or state unknown; stop it before confirming.".into()),
        Err(error) => Some(format!(
            "Managed inspection failed; stop cannot be proven: {error:#}"
        )),
    }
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
            return Ok(HttpResponse::Conflict()
                .body("Missing or invalid review scope. Refresh and confirm again."))
        }
    };
    let Some(digest) = form
        .digest
        .as_deref()
        .filter(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()))
    else {
        return Ok(HttpResponse::Conflict()
            .body("Missing or invalid review digest. Refresh and confirm again."));
    };
    let guard = match crate::server_transition::acquire(&state.dirs).await {
        Ok(guard) => guard,
        Err(error) => {
            return Ok(HttpResponse::Conflict().body(format!(
                "Apply unavailable: {error:#}. Refresh before confirming."
            )))
        }
    };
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
            return Ok(HttpResponse::Conflict().body(format!(
                "Apply rejected: {error:#}. Refresh and make a fresh decision."
            )))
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
    if req.headers().contains_key("HX-Request") {
        return Ok(HttpResponse::Ok()
            .insert_header(("HX-Redirect", "/quma/mods#queue"))
            .body(message));
    }
    Ok(HttpResponse::SeeOther()
        .insert_header(("Location", "/quma/mods#queue"))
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
