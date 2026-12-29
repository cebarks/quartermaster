use super::*;
use crate::queue::stage::{removal_preview, stage_lifecycle, RemovalPreview, RemovalRoot};

#[derive(serde::Deserialize)]
pub struct LifecycleForm {
    csrf_token: String,
    digest: Option<String>,
    desired: Option<String>,
}

#[derive(Template)]
#[template(path = "mods/removal_preview.html")]
struct RemovalTemplate {
    preview: RemovalPreview,
    user: SessionUser,
    csrf_token: String,
    nav: NavContext,
    flash: Option<FlashMessage>,
    action: String,
}

async fn preview(
    state: Data<AppState>,
    req: HttpRequest,
    session: Session,
    root: RemovalRoot,
) -> actix_web::Result<HttpResponse> {
    let user = require_auth(&req)?;
    require_permission(&user, Permission::ModsRemove)?;
    let db = state.db.clone();
    let result = web::block(move || {
        let db = db.lock();
        let tx = db.conn().unchecked_transaction()?;
        let result = removal_preview(&db, root)?;
        tx.commit()?;
        anyhow::Ok(result)
    })
    .await
    .map_err(WebError::from)?;
    let preview = match result {
        Ok(preview) => preview,
        Err(error) => {
            return Ok(HttpResponse::Conflict()
                .content_type("text/plain; charset=utf-8")
                .body(error.to_string()))
        }
    };
    let template = RemovalTemplate {
        preview,
        user,
        csrf_token: crate::web::csrf::get_or_create_token(&session),
        nav: NavContext::from_state(&state),
        flash: take_flash(&session),
        action: format!("/quma/{}s/{}/remove", root.kind(), root.id()),
    };
    Ok(HttpResponse::Ok()
        .content_type("text/html; charset=utf-8")
        .body(template.render().map_err(WebError::from)?))
}

async fn stage(
    state: Data<AppState>,
    req: HttpRequest,
    session: Session,
    form: Form<LifecycleForm>,
    root: RemovalRoot,
    remove: bool,
) -> actix_web::Result<HttpResponse> {
    let user = require_auth(&req)?;
    require_permission(
        &user,
        if remove {
            Permission::ModsRemove
        } else {
            Permission::ModsDisable
        },
    )?;
    if !crate::web::csrf::validate_token(&session, &form.csrf_token) {
        return Err(WebError::Forbidden.into());
    }
    let action = if remove {
        QueueAction::Remove
    } else {
        match form.desired.as_deref() {
            Some("enable") => QueueAction::Enable,
            Some("disable") => QueueAction::Disable,
            _ => {
                return Err(WebError::BadRequest(
                    "Select an explicit enable or disable desire; refresh the mod page".into(),
                )
                .into())
            }
        }
    };
    let db = state.db.clone();
    let digest = form.digest.clone();
    let result = web::block(move || {
        stage_lifecycle(&db.lock(), root, action, digest.as_deref(), &user.username)
    })
    .await
    .map_err(WebError::from)?;
    match result {
        Ok(_) => {
            set_flash(&session, "Change staged (or already staged); live installation unchanged. A queue manager must review and Apply.", FlashType::Success);
            if req.headers().contains_key("HX-Request") {
                Ok(HttpResponse::Ok()
                    .insert_header(("HX-Redirect", "/quma/mods"))
                    .finish())
            } else {
                Ok(HttpResponse::SeeOther()
                    .insert_header(("Location", "/quma/mods"))
                    .finish())
            }
        }
        Err(error) => Ok(HttpResponse::Conflict()
            .content_type("text/plain; charset=utf-8")
            .body(error.to_string())),
    }
}

pub async fn removal_preview_mod(
    state: Data<AppState>,
    path: Path<i64>,
    req: HttpRequest,
    session: Session,
) -> actix_web::Result<HttpResponse> {
    preview(state, req, session, RemovalRoot::Mod(path.into_inner())).await
}
pub async fn removal_preview_addon(
    state: Data<AppState>,
    path: Path<i64>,
    req: HttpRequest,
    session: Session,
) -> actix_web::Result<HttpResponse> {
    preview(state, req, session, RemovalRoot::Addon(path.into_inner())).await
}
pub async fn remove_mod(
    state: Data<AppState>,
    path: Path<i64>,
    req: HttpRequest,
    session: Session,
    form: Form<LifecycleForm>,
) -> actix_web::Result<HttpResponse> {
    stage(
        state,
        req,
        session,
        form,
        RemovalRoot::Mod(path.into_inner()),
        true,
    )
    .await
}
pub async fn remove_addon(
    state: Data<AppState>,
    path: Path<i64>,
    req: HttpRequest,
    session: Session,
    form: Form<LifecycleForm>,
) -> actix_web::Result<HttpResponse> {
    stage(
        state,
        req,
        session,
        form,
        RemovalRoot::Addon(path.into_inner()),
        true,
    )
    .await
}
pub async fn toggle_disable(
    state: Data<AppState>,
    path: Path<i64>,
    req: HttpRequest,
    session: Session,
    form: Form<LifecycleForm>,
) -> actix_web::Result<HttpResponse> {
    stage(
        state,
        req,
        session,
        form,
        RemovalRoot::Mod(path.into_inner()),
        false,
    )
    .await
}
pub async fn toggle_addon_disable(
    state: Data<AppState>,
    path: Path<i64>,
    req: HttpRequest,
    session: Session,
    form: Form<LifecycleForm>,
) -> actix_web::Result<HttpResponse> {
    stage(
        state,
        req,
        session,
        form,
        RemovalRoot::Addon(path.into_inner()),
        false,
    )
    .await
}
