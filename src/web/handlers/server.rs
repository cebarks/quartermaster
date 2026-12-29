use actix_session::Session;
use actix_web::web::{Data, Form};
use actix_web::{HttpRequest, HttpResponse};

use crate::db::rbac::Permission;
use crate::server_transition;
use crate::web::auth::{require_auth, require_permission};
use crate::web::error::WebError;
use crate::web::flash::{set_flash, FlashType};
use crate::web::sse::ServerEvent;
use crate::web::state::AppState;

#[derive(Clone, Copy)]
enum Action {
    Start,
    Stop,
    Restart,
}

impl Action {
    fn status(self) -> &'static str {
        match self {
            Self::Start => "starting",
            Self::Stop => "stopping",
            Self::Restart => "restarting",
        }
    }
}

struct TransitionStatus(Data<AppState>);
impl Drop for TransitionStatus {
    fn drop(&mut self) {
        self.0.set_server_transition(None);
        let _ = self.0.events.send(ServerEvent::ServerTransition);
    }
}

async fn run_lifecycle(state: Data<AppState>, action: Action) -> anyhow::Result<()> {
    let config = state.config_cloned();
    let container = config.server_container.as_ref().ok_or_else(|| {
        anyhow::anyhow!("No server_container configured. Set it in quartermaster.toml.")
    })?;
    let mgr = state.container_mgr.as_ref().ok_or_else(|| {
        anyhow::anyhow!("Podman socket not available. Ensure podman.socket is enabled.")
    })?;
    let guard = if matches!(action, Action::Stop) {
        server_transition::acquire_for_stop(&state.dirs).await?
    } else {
        server_transition::acquire(&state.dirs).await?
    };
    if crate::headless::b1::enabled(&config) && !matches!(action, Action::Stop) {
        crate::headless::b1::release::discover_for_start(&state.dirs, &state.forge).await;
    }
    state.set_server_transition(Some(action.status()));
    let _status = TransitionStatus(state.clone());
    let _ = state.events.send(ServerEvent::ServerTransition);

    if matches!(action, Action::Stop | Action::Restart) {
        if matches!(action, Action::Restart) {
            let db = state.db.lock();
            server_transition::preflight_clean_publication(&db)?;
        }
        mgr.stop(container).await?;
    }
    if matches!(action, Action::Stop) && server_transition::restore_recovery_pending(&state.dirs) {
        return Ok(());
    }
    // Inspection is authoritative even following Stop; failure cannot continue to drain/start.
    let _prepared = server_transition::prepare_update(
        guard.clone(),
        &config,
        &state.dirs,
        Some(mgr),
        Some(state.svm.clone()),
    )
    .await?;
    if !matches!(action, Action::Stop) {
        let prepared = _prepared.clone();
        let db = state.db.clone();
        let dirs = state.dirs.clone();
        actix_web::web::block(move || {
            server_transition::recover_and_require_clean_shared(&prepared, &db, &dirs)
        })
        .await??;
    }
    if config.auto_drain_on_lifecycle && matches!(action, Action::Restart) {
        if let Err(e) = super::queue::drain_automatic_under_transition(&state, guard.clone()).await
        {
            if !e.is::<super::queue::QueueApplyFailures>() {
                return Err(e);
            }
            // Preserve restart's existing best-effort per-item drain policy. Preparation
            // failures are different: they must prevent mount/start entirely.
            tracing::warn!(err = %e, "some queued operations failed during restart; retained for retry");
        }
    }
    if !matches!(action, Action::Stop) {
        let prepared = _prepared.clone();
        let db = state.db.clone();
        let dirs = state.dirs.clone();
        actix_web::web::block(move || {
            server_transition::recover_and_require_clean_shared(&prepared, &db, &dirs)
        })
        .await??;
        if crate::headless::b1::enabled(&config) {
            server_transition::activate_fika_release_shared(
                &state.dirs,
                state.db.clone(),
                _prepared.clone(),
            )
            .await?;
        }
        server_transition::start_prepared(_prepared, &state.dirs, mgr, container).await?;
        if let Some(svm) = state.svm.write().as_mut() {
            svm.clear_dirty();
        }
    }
    Ok(())
}

async fn lifecycle_response(
    state: Data<AppState>,
    req: HttpRequest,
    session: Session,
    form: Form<crate::web::csrf::CsrfForm>,
    action: Action,
) -> actix_web::Result<HttpResponse> {
    let user = require_auth(&req)?;
    require_permission(&user, Permission::ServerControl)?;
    if !crate::web::csrf::validate_token(&session, &form.csrf_token) {
        return Err(WebError::Forbidden.into());
    }
    // A disconnected requester must not abandon an in-flight lifecycle operation.
    let result = tokio::spawn(run_lifecycle(state, action)).await;
    match result {
        Ok(Ok(())) => {
            let msg = match action {
                Action::Start => "Server starting",
                Action::Stop => "Server stopped",
                Action::Restart => "Server restarted",
            };
            set_flash(&session, msg, FlashType::Success);
        }
        other => {
            let error = match other {
                Ok(Err(e)) => format!("{e:#}"),
                Err(e) => e.to_string(),
                _ => unreachable!(),
            };
            tracing::error!(err = %error, "server lifecycle operation failed");
            set_flash(
                &session,
                &format!("Server operation failed: {error}"),
                FlashType::Error,
            );
        }
    }
    Ok(HttpResponse::SeeOther()
        .insert_header(("Location", "/quma/"))
        .finish())
}

pub async fn start_server(
    state: Data<AppState>,
    req: HttpRequest,
    session: Session,
    form: Form<crate::web::csrf::CsrfForm>,
) -> actix_web::Result<HttpResponse> {
    lifecycle_response(state, req, session, form, Action::Start).await
}

pub async fn stop_server(
    state: Data<AppState>,
    req: HttpRequest,
    session: Session,
    form: Form<crate::web::csrf::CsrfForm>,
) -> actix_web::Result<HttpResponse> {
    lifecycle_response(state, req, session, form, Action::Stop).await
}

pub async fn restart_server(
    state: Data<AppState>,
    req: HttpRequest,
    session: Session,
    form: Form<crate::web::csrf::CsrfForm>,
) -> actix_web::Result<HttpResponse> {
    lifecycle_response(state, req, session, form, Action::Restart).await
}
