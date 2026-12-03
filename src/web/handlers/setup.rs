use actix_session::Session;
use actix_web::{web, HttpRequest, HttpResponse};
use askama::Template;

use crate::web::auth::{require_auth, SessionUser};
use crate::web::bootstrap::{for_instance, generate_bash_script, generate_powershell_script};
use crate::web::convoy_bootstrap::build_convoy_bootstrap;
use crate::web::error::WebError;
use crate::web::flash::{take_flash, FlashMessage};
use crate::web::handlers::join::{build_spt_server_url, DEFAULT_SERVER_NAME};
use crate::web::nav::NavContext;
use crate::web::state::AppState;

#[derive(Template)]
#[template(path = "setup.html")]
struct SetupTemplate {
    user: SessionUser,
    nav: NavContext,
    flash: Option<FlashMessage>,
    csrf_token: String,
    server_name: String,
    spt_version: String,
    spt_server_url: String,
    fika_installed: bool,
    external_url_configured: bool,
}

pub async fn setup_page(
    state: web::Data<AppState>,
    req: HttpRequest,
    session: Session,
) -> actix_web::Result<HttpResponse> {
    let user = require_auth(&req)?;
    let flash = take_flash(&session);
    let nav = NavContext::from_state(&state);
    let csrf_token = crate::web::csrf::get_or_create_token(&session);

    let config = state.config.read();
    let server_name = config
        .server_name
        .clone()
        .unwrap_or_else(|| DEFAULT_SERVER_NAME.to_string());
    let external_url = config.external_url.clone();
    drop(config);

    let external_url_configured = external_url.as_ref().is_some_and(|u| !u.is_empty());
    let spt_server_url = match &external_url {
        Some(url) => build_spt_server_url(url),
        None => String::new(),
    };

    let tmpl = SetupTemplate {
        user,
        nav,
        flash,
        csrf_token,
        server_name,
        spt_version: state.spt_info.spt_version.clone(),
        spt_server_url,
        fika_installed: state.fika_installed,
        external_url_configured,
    };

    Ok(HttpResponse::Ok()
        .content_type("text/html")
        .body(tmpl.render().map_err(WebError::from)?))
}

pub async fn setup_bootstrap_bash(
    state: web::Data<AppState>,
    req: HttpRequest,
) -> actix_web::Result<HttpResponse> {
    require_auth(&req)?;

    let (external_url, server_name) = {
        let config = state.config.read();
        let external_url = match &config.external_url {
            Some(url) if !url.is_empty() => url.clone(),
            _ => {
                return Ok(HttpResponse::ServiceUnavailable()
                    .content_type("text/plain")
                    .body("Bootstrap not configured: external_url is required"));
            }
        };
        let server_name = config
            .server_name
            .clone()
            .unwrap_or_else(|| DEFAULT_SERVER_NAME.to_string());
        (external_url, server_name)
    };

    let spt_server_url = build_spt_server_url(&external_url);

    let archive_url = format!(
        "{}/quma/setup/convoy.zip",
        external_url.trim_end_matches('/')
    );
    let bootstrap = for_instance(&state, server_name, archive_url, spt_server_url).await?;
    let script = generate_bash_script(&bootstrap);

    Ok(HttpResponse::Ok()
        .content_type("text/x-shellscript")
        .insert_header((
            "content-disposition",
            "attachment; filename=\"quma-bootstrap.sh\"",
        ))
        .insert_header(("referrer-policy", "no-referrer"))
        .body(script))
}

pub async fn setup_bootstrap_powershell(
    state: web::Data<AppState>,
    req: HttpRequest,
) -> actix_web::Result<HttpResponse> {
    require_auth(&req)?;

    let (external_url, server_name) = {
        let config = state.config.read();
        let external_url = match &config.external_url {
            Some(url) if !url.is_empty() => url.clone(),
            _ => {
                return Ok(HttpResponse::ServiceUnavailable()
                    .content_type("text/plain")
                    .body("Bootstrap not configured: external_url is required"));
            }
        };
        let server_name = config
            .server_name
            .clone()
            .unwrap_or_else(|| DEFAULT_SERVER_NAME.to_string());
        (external_url, server_name)
    };

    let spt_server_url = build_spt_server_url(&external_url);

    let archive_url = format!(
        "{}/quma/setup/convoy.zip",
        external_url.trim_end_matches('/')
    );
    let bootstrap = for_instance(&state, server_name, archive_url, spt_server_url).await?;
    let script = generate_powershell_script(&bootstrap);

    Ok(HttpResponse::Ok()
        .content_type("text/plain")
        .insert_header((
            "content-disposition",
            "attachment; filename=\"quma-bootstrap.ps1\"",
        ))
        .insert_header(("referrer-policy", "no-referrer"))
        .body(script))
}

/// Cookie-free bootstrap payload, restricted to the two installed Convoy DLLs.
pub async fn setup_convoy_zip(
    state: web::Data<AppState>,
    _req: HttpRequest,
) -> actix_web::Result<HttpResponse> {
    let db = state.db.clone();
    let files = web::block(move || {
        let db = db.lock();
        let convoy = db.get_mod_by_forge_id(2806)?;
        match convoy.filter(|convoy| !convoy.disabled) {
            Some(convoy) => db.get_files_for_mod(convoy.id),
            None => Ok(Vec::new()),
        }
    })
    .await
    .map_err(WebError::from)?
    .map_err(WebError::from)?;

    let dirs = state.dirs.clone();
    let archive = web::block(move || build_convoy_bootstrap(&dirs, &files))
        .await
        .map_err(WebError::from)?;
    match archive {
        Ok(bytes) => Ok(HttpResponse::Ok()
            .content_type("application/zip")
            .insert_header((
                "content-disposition",
                "attachment; filename=\"convoy-bootstrap.zip\"",
            ))
            .body(bytes)),
        Err(error) => {
            tracing::warn!(error = %error, "Convoy bootstrap unavailable");
            Ok(HttpResponse::ServiceUnavailable()
                .content_type("text/plain")
                .body("Convoy bootstrap is unavailable"))
        }
    }
}
