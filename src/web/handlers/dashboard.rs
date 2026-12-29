use actix_session::Session;
use actix_web::web::{self, Data, Html};
use actix_web::HttpRequest;
use askama::Template;

use crate::db::rbac::Permission;
use crate::health::{self, ServerHealth};
use crate::server_detect::resolve_server_addr;
use crate::spt::server::SptClient;
use crate::web::auth::{require_auth, SessionUser};
use crate::web::error::WebError;
use crate::web::flash::{take_flash, FlashMessage};
use crate::web::nav::NavContext;
use crate::web::state::AppState;

#[allow(unused_imports)]
mod filters {
    pub use crate::web::template_filters::*;
}

#[derive(Template)]
#[template(path = "dashboard.html")]
struct DashboardTemplate {
    user: SessionUser,
    spt_version: String,
    tarkov_version: String,
    linked_profile: bool,
    latest_raid: Option<crate::db::raids::Raid>,
    flash: Option<FlashMessage>,
    csrf_token: String,
    nav: NavContext,
}

pub async fn dashboard(
    state: Data<AppState>,
    req: HttpRequest,
    session: Session,
) -> actix_web::Result<Html> {
    let user = require_auth(&req)?;
    let flash = take_flash(&session);
    let csrf_token = crate::web::csrf::get_or_create_token(&session);

    let db = state.db.clone();
    let user_id = user.user_id;
    let (linked_profile, latest_raid) = web::block(move || {
        let db = db.lock();
        let linked = db
            .get_user_by_id(user_id)?
            .and_then(|u| u.spt_profile_id)
            .is_some_and(|id| !id.is_empty());
        let latest = db.get_raids_for_user(user_id, 1, 0)?.into_iter().next();
        Ok::<_, anyhow::Error>((linked, latest))
    })
    .await
    .map_err(WebError::from)?
    .map_err(WebError::from)?;
    let nav = NavContext::from_state(&state);
    let tmpl = DashboardTemplate {
        user,
        linked_profile,
        latest_raid,
        spt_version: state.spt_info.spt_version.clone(),
        tarkov_version: state.spt_info.tarkov_version.clone(),
        flash,
        csrf_token,
        nav,
    };
    Ok(Html::new(tmpl.render().map_err(WebError::from)?))
}

// -- Partials --

#[derive(Template)]
#[template(path = "partials/dashboard_server.html")]
struct DashboardServerTemplate {
    report: ServerHealth,
    user: SessionUser,
    csrf_token: String,
}

pub async fn server_partial(
    state: Data<AppState>,
    req: HttpRequest,
    session: Session,
) -> actix_web::Result<Html> {
    let user = require_auth(&req)?;
    let csrf_token = crate::web::csrf::get_or_create_token(&session);

    let (host, port) = resolve_server_addr(&state.config(), &state.dirs);
    let spt_client = SptClient::new(&host, port).map_err(WebError::from)?;
    let address = spt_client.base_url().to_string();

    let mut report = health::check_server(&spt_client, &state.spt_info.spt_version, &address).await;

    if user.has_permission(Permission::ServerControl) || user.has_permission(Permission::ServerLogs)
    {
        let (started_at, transition) = fetch_server_context(&state).await;
        report.started_at = started_at;
        report.transition = transition;
    }
    if !user.has_permission(Permission::ServerLogs) {
        report.error = None;
    }

    let tmpl = DashboardServerTemplate {
        report,
        user,
        csrf_token,
    };
    Ok(Html::new(tmpl.render().map_err(WebError::from)?))
}

#[derive(Template)]
#[template(path = "partials/dashboard_mods.html")]
struct DashboardModsTemplate {
    installed_count: i64,
    pending_count: Option<i64>,
    decisions_count: Option<i64>,
    requests: Vec<(String, String)>,
}

pub async fn mods_partial(state: Data<AppState>, req: HttpRequest) -> actix_web::Result<Html> {
    let user = require_auth(&req)?;
    let db = state.db.clone();
    let tmpl = web::block(move || {
        let db = db.lock();
        let installed_count =
            db.conn()
                .query_row("SELECT COUNT(*) FROM installed_mods", [], |r| r.get(0))?;
        let pending_count = if user.has_permission(Permission::QueueManage) {
            Some(db.conn().query_row(
                "SELECT COUNT(*) FROM pending_operations WHERE review_policy = 'review_required'",
                [],
                |r| r.get(0),
            )?)
        } else {
            None
        };
        let decisions_count = if user.has_permission(Permission::RequestsResolve) {
            Some(db.conn().query_row(
                "SELECT COUNT(*) FROM mod_requests WHERE status = 'pending'",
                [],
                |r| r.get(0),
            )?)
        } else {
            None
        };
        Ok::<_, anyhow::Error>(DashboardModsTemplate {
            installed_count,
            pending_count,
            decisions_count,
            requests: db.recent_own_request_progress(user.user_id)?,
        })
    })
    .await
    .map_err(WebError::from)?
    .map_err(WebError::from)?;
    Ok(Html::new(tmpl.render().map_err(WebError::from)?))
}

#[derive(Template)]
#[template(path = "partials/dashboard_players.html")]
struct DashboardPlayersTemplate {
    players: Vec<crate::fika::client::FikaPlayerPresence>,
    available: bool,
    user: SessionUser,
    csrf_token: String,
}

pub async fn players_partial(
    state: Data<AppState>,
    req: HttpRequest,
    session: Session,
) -> actix_web::Result<Html> {
    let user = require_auth(&req)?;
    let csrf_token = crate::web::csrf::get_or_create_token(&session);

    let (players, available) = match state.fika_client.as_ref() {
        Some(client) => match client.presence().await {
            Ok(p) => (p, true),
            Err(error) => {
                tracing::warn!(error = %error, "failed to fetch Fika player presence");
                (vec![], false)
            }
        },
        None => (vec![], false),
    };

    let tmpl = DashboardPlayersTemplate {
        players,
        available,
        user,
        csrf_token,
    };
    Ok(Html::new(tmpl.render().map_err(WebError::from)?))
}

pub(crate) async fn fetch_server_context(state: &AppState) -> (Option<String>, Option<String>) {
    let container_name = state.config().server_container.clone();
    let started_at = if let (Some(container), Some(mgr)) =
        (container_name.as_deref(), state.container_mgr.as_ref())
    {
        mgr.container_started_at(container).await.ok().flatten()
    } else {
        None
    };
    let transition = state.get_server_transition();
    (started_at, transition)
}

// -- Broadcast handlers --

#[derive(serde::Deserialize)]
pub struct BroadcastForm {
    pub csrf_token: String,
    pub message: String,
    pub icon: u8,
}

pub async fn broadcast(
    state: Data<AppState>,
    req: HttpRequest,
    session: Session,
    form: web::Form<BroadcastForm>,
) -> actix_web::Result<actix_web::HttpResponse> {
    use crate::db::rbac::Permission;
    use crate::web::auth::require_permission;
    use crate::web::flash::{set_flash, FlashType};

    let user = require_auth(&req)?;
    require_permission(&user, Permission::ServerControl)?;
    if !crate::web::csrf::validate_token(&session, &form.csrf_token) {
        return Err(WebError::Forbidden.into());
    }
    let fika_client = match state.fika_client.as_ref() {
        Some(c) => c,
        None => {
            set_flash(&session, "Fika integration not available", FlashType::Error);
            return Ok(actix_web::HttpResponse::SeeOther()
                .insert_header(("Location", "/quma/"))
                .finish());
        }
    };
    let msg = &form.message[..form.message.floor_char_boundary(255)];
    match fika_client.push_notification(msg, form.icon).await {
        Ok(()) => set_flash(&session, "Broadcast sent", FlashType::Success),
        Err(e) => set_flash(
            &session,
            &format!("Broadcast failed: {e}"),
            FlashType::Error,
        ),
    }
    Ok(actix_web::HttpResponse::SeeOther()
        .insert_header(("Location", "/quma/"))
        .finish())
}

#[derive(serde::Deserialize)]
pub struct SendMessageForm {
    pub csrf_token: String,
    pub message: String,
}

pub async fn send_player_message(
    state: Data<AppState>,
    req: HttpRequest,
    session: Session,
    path: web::Path<String>,
    form: web::Form<SendMessageForm>,
) -> actix_web::Result<actix_web::HttpResponse> {
    use crate::db::rbac::Permission;
    use crate::web::auth::require_permission;
    use crate::web::flash::{set_flash, FlashType};

    let user = require_auth(&req)?;
    require_permission(&user, Permission::ServerControl)?;
    if !crate::web::csrf::validate_token(&session, &form.csrf_token) {
        return Err(WebError::Forbidden.into());
    }
    let profile_id = path.into_inner();
    let fika_client = match state.fika_client.as_ref() {
        Some(c) => c,
        None => {
            set_flash(&session, "Fika integration not available", FlashType::Error);
            return Ok(actix_web::HttpResponse::SeeOther()
                .insert_header(("Location", "/quma/"))
                .finish());
        }
    };
    let msg = &form.message[..form.message.floor_char_boundary(255)];
    match fika_client.send_message(&profile_id, msg).await {
        Ok(()) => set_flash(&session, "Message sent", FlashType::Success),
        Err(e) => set_flash(
            &session,
            &format!("Send message failed: {e}"),
            FlashType::Error,
        ),
    }
    Ok(actix_web::HttpResponse::SeeOther()
        .insert_header(("Location", "/quma/"))
        .finish())
}
