#[allow(dead_code)]
mod common;

use actix_web::{http::StatusCode, test};
use common::{TestApp, TestAppBuilder};
use std::io::{Cursor, Read};

const FILES: [&str; 2] = [
    "BepInEx/plugins/Convoy/Convoy.dll",
    "BepInEx/plugins/Convoy/System.IO.Hashing.dll",
];

fn write(root: &std::path::Path, path: &str, bytes: &[u8]) {
    let path = root.join(path);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, bytes).unwrap();
}

fn seed(app: &TestApp) -> i64 {
    let db = app.db.lock();
    let id = db
        .insert_mod(Some(2806), None, "Convoy", None, "1", "forge", None, None)
        .unwrap();
    for path in FILES {
        db.insert_file(id, path, None, None).unwrap();
        write(&app.dirs().spt_server, path, b"base");
    }
    db.insert_file(id, "BepInEx/plugins/Other.dll", None, None)
        .unwrap();
    write(
        &app.dirs().spt_server,
        "BepInEx/plugins/Other.dll",
        b"private",
    );
    id
}

async fn assert_archive(response: actix_web::dev::ServiceResponse) {
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.headers().get("content-disposition").unwrap(),
        "attachment; filename=\"convoy-bootstrap.zip\""
    );
    let mut zip = zip::ZipArchive::new(Cursor::new(test::read_body(response).await)).unwrap();
    assert_eq!(zip.len(), 2);
    for (path, expected) in FILES
        .into_iter()
        .zip([b"upper".as_slice(), b"overlay".as_slice()])
    {
        let mut bytes = Vec::new();
        zip.by_name(path).unwrap().read_to_end(&mut bytes).unwrap();
        assert_eq!(bytes, expected);
    }
}

#[actix_web::test]
async fn bootstrap_archive_contains_only_convoy_dlls() {
    let mut app = TestAppBuilder::new().with_nested_layout().build().await;
    seed(&app);
    write(&app.dirs().mod_overlay(), FILES[0], b"overlay");
    write(&app.dirs().mod_overlay(), FILES[1], b"overlay");
    write(&app.dirs().runtime_upper(), FILES[0], b"upper");
    assert_archive(app.get("/quma/setup/convoy.zip").await).await;
}

#[actix_web::test]
async fn retired_full_pack_routes_never_return_zip_payloads() {
    for governed in [false, true] {
        let mut app = TestAppBuilder::new()
            .with_nested_layout()
            .with_invite("quma-retired", None)
            .build()
            .await;
        if governed {
            app.enable_fixture_governor();
        }
        seed(&app);
        for path in [
            "/quma/setup/mods.zip",
            "/quma/join/mods.zip?code=quma-retired",
        ] {
            let response = app.get(path).await;
            assert_ne!(response.status(), StatusCode::OK, "{path}");
            assert_ne!(
                response
                    .headers()
                    .get("content-type")
                    .and_then(|v| v.to_str().ok()),
                Some("application/zip"),
                "{path}"
            );
            let body = test::read_body(response).await;
            assert!(!body.starts_with(b"PK"), "{path} returned ZIP bytes");
        }
    }
}

#[actix_web::test]
async fn bootstrap_requires_both_enabled_tracked_files() {
    for case in [
        "absent",
        "disabled",
        "untracked",
        "empty",
        "missing",
        "wrong-owner",
    ] {
        let mut app = TestAppBuilder::new().with_nested_layout().build().await;
        if case != "absent" {
            let id = seed(&app);
            match case {
                "disabled" => {
                    app.db.lock().set_mod_disabled(id, true).unwrap();
                }
                "untracked" | "wrong-owner" => {
                    app.db.lock().delete_files_for_mod(id).unwrap();
                    if case == "wrong-owner" {
                        let db = app.db.lock();
                        let other = db
                            .insert_mod(None, None, "Other", None, "1", "local", None, None)
                            .unwrap();
                        for path in FILES {
                            db.insert_file(other, path, None, None).unwrap();
                        }
                    }
                }
                "empty" => write(&app.dirs().spt_server, FILES[1], b""),
                "missing" => std::fs::remove_file(app.dirs().spt_server.join(FILES[1])).unwrap(),
                _ => unreachable!(),
            }
        }
        assert_eq!(
            app.get("/quma/setup/convoy.zip").await.status(),
            StatusCode::SERVICE_UNAVAILABLE,
            "{case}"
        );
    }
}

#[actix_web::test]
async fn bootstrap_scripts_require_bootstrappable_convoy() {
    for case in [
        "absent",
        "disabled",
        "untracked",
        "missing",
        "empty",
        "whiteout",
    ] {
        let mut app = TestAppBuilder::new()
            .with_nested_layout()
            .with_external_url("https://example.test")
            .with_invite("valid", None)
            .build()
            .await;
        if case != "absent" {
            let id = seed(&app);
            match case {
                "disabled" => {
                    app.db.lock().set_mod_disabled(id, true).unwrap();
                }
                "untracked" => {
                    app.db.lock().delete_files_for_mod(id).unwrap();
                }
                "missing" => std::fs::remove_file(app.dirs().spt_server.join(FILES[0])).unwrap(),
                "empty" => write(&app.dirs().spt_server, FILES[0], b""),
                "whiteout" => write(
                    &app.dirs().runtime_upper(),
                    "BepInEx/plugins/Convoy/.wh.Convoy.dll",
                    b"",
                ),
                _ => unreachable!(),
            }
        }
        for suffix in ["sh", "ps1"] {
            let response = app
                .get(&format!("/quma/join/bootstrap.{suffix}?code=valid"))
                .await;
            assert_eq!(
                response.status(),
                StatusCode::UNPROCESSABLE_ENTITY,
                "{case}/{suffix}"
            );
            let body = test::read_body(response).await;
            assert!(String::from_utf8_lossy(&body).contains("Convoy bootstrap is unavailable"));
        }
    }
}

#[actix_web::test]
async fn bootstrap_scripts_require_only_convoy_and_use_invite_archive() {
    use base64::Engine as _;
    let mut app = TestAppBuilder::new()
        .with_nested_layout()
        .with_external_url("https://example.test")
        .with_invite("valid", None)
        .build()
        .await;
    seed(&app);
    for suffix in ["sh", "ps1"] {
        let response = app
            .get(&format!("/quma/join/bootstrap.{suffix}?code=valid"))
            .await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = String::from_utf8(test::read_body(response).await.to_vec()).unwrap();
        let marker = if suffix == "sh" {
            "base64.b64decode('"
        } else {
            "FromBase64String('"
        };
        let encoded = body
            .split(marker)
            .nth(1)
            .unwrap()
            .split('\'')
            .next()
            .unwrap();
        let config: serde_json::Value = serde_json::from_slice(
            &base64::engine::general_purpose::STANDARD
                .decode(encoded)
                .unwrap(),
        )
        .unwrap();
        assert_eq!(config["required_files"], serde_json::json!(FILES));
        assert!(config["archive_url"]
            .as_str()
            .unwrap()
            .ends_with("/quma/join/convoy.zip?code=valid"));
    }
}

#[actix_web::test]
async fn bootstrap_obeys_overlay_whiteouts_and_rejects_unsafe_paths() {
    use std::os::unix::fs::symlink;
    for case in [
        "whiteout",
        "opaque",
        "escape",
        "alias",
        "directory",
        "unsafe-tracked",
    ] {
        let mut app = TestAppBuilder::new().with_nested_layout().build().await;
        let id = seed(&app);
        let upper = app.dirs().runtime_upper();
        match case {
            "whiteout" => write(&upper, "BepInEx/plugins/Convoy/.wh.Convoy.dll", b""),
            "opaque" => write(&upper, "BepInEx/plugins/Convoy/.wh..wh..opq", b""),
            "escape" => {
                let target = app._tmp_dir.path().join("secret");
                std::fs::write(&target, b"secret").unwrap();
                std::fs::create_dir_all(upper.join("BepInEx/plugins/Convoy")).unwrap();
                symlink(target, upper.join(FILES[0])).unwrap();
            }
            "alias" => {
                write(
                    &upper,
                    "BepInEx/plugins/Convoy/unrelated.dll",
                    b"not Convoy",
                );
                symlink("unrelated.dll", upper.join(FILES[0])).unwrap();
            }
            "directory" => std::fs::create_dir_all(upper.join(FILES[0])).unwrap(),
            "unsafe-tracked" => {
                let db = app.db.lock();
                db.delete_files_for_mod(id).unwrap();
                db.insert_file(id, "../BepInEx/plugins/Convoy/Convoy.dll", None, None)
                    .unwrap();
                db.insert_file(id, FILES[1], None, None).unwrap();
            }
            _ => unreachable!(),
        }
        assert_eq!(
            app.get("/quma/setup/convoy.zip").await.status(),
            StatusCode::SERVICE_UNAVAILABLE,
            "{case}"
        );
    }
}

#[actix_web::test]
async fn bootstrap_invite_and_governor_boundaries() {
    for governed in [false, true] {
        let mut app = TestAppBuilder::new()
            .with_nested_layout()
            .with_invite("valid", None)
            .with_invite("expired", Some("2000-01-01T00:00:00Z"))
            .build()
            .await;
        seed(&app);
        if governed {
            app.enable_fixture_governor();
        }
        for code in ["invalid", "expired", ""] {
            assert_eq!(
                app.get(&format!("/quma/join/convoy.zip?code={code}"))
                    .await
                    .status(),
                StatusCode::BAD_REQUEST
            );
        }
        assert_eq!(
            app.get("/quma/join/convoy.zip?code=valid").await.status(),
            StatusCode::OK
        );
        // Both route registrations retain the governor, which shares this IP's budget.
        for _ in 0..4 {
            assert_eq!(
                app.get("/quma/join/convoy.zip?code=valid").await.status(),
                StatusCode::OK
            );
        }
        assert_eq!(
            app.get("/quma/join/convoy.zip?code=valid").await.status(),
            if governed {
                StatusCode::TOO_MANY_REQUESTS
            } else {
                StatusCode::OK
            }
        );
        // Fresh quota isolates the cookie-free Setup endpoint's boundary.
        if governed {
            app.enable_fixture_governor();
        }
        for _ in 0..8 {
            assert_eq!(
                app.get("/quma/setup/convoy.zip").await.status(),
                StatusCode::OK
            );
        }
        assert_eq!(
            app.get("/quma/setup/convoy.zip").await.status(),
            if governed {
                StatusCode::TOO_MANY_REQUESTS
            } else {
                StatusCode::OK
            }
        );
    }
}
