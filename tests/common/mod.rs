use actix_governor::{
    governor::middleware::NoOpMiddleware, GovernorConfig, GovernorConfigBuilder, PeerIpKeyExtractor,
};
use std::sync::Arc;

use actix_web::cookie::Key;
use actix_web::dev::{Service, ServiceResponse};
use actix_web::test::{self, TestRequest};
use actix_web::{middleware, web, App};
use parking_lot::Mutex;
use tempfile::TempDir;

use spt_quartermaster::config::Config;
use spt_quartermaster::db::Database;
use spt_quartermaster::forge::client::ForgeClient;
use spt_quartermaster::spt::detect::SptInfo;
use spt_quartermaster::spt::game_data::GameData;
use spt_quartermaster::web::state::AppState;
use spt_quartermaster::web::{configure_app, proxy_metrics::ProxyMetrics};

/// Test app builder for integration tests.
pub struct TestAppBuilder {
    users: Vec<(String, String, String)>,
    mods: Vec<(i64, String, String)>,
    invites: Vec<(String, Option<String>)>, // (code, expires_at)
    external_url: Option<String>,
    mock_server: Option<wiremock::MockServer>,
    api_token: Option<String>,
    proxy_auth: bool,
    nested_layout: bool,
    fika_installed: bool,
    mock_fika: bool,
    managed_container: Option<String>,
    headless_service: bool,
    fika_client: Option<Arc<spt_quartermaster::fika::client::FikaClient>>,
}

impl TestAppBuilder {
    pub fn new() -> Self {
        Self {
            users: Vec::new(),
            mods: Vec::new(),
            invites: Vec::new(),
            external_url: None,
            mock_server: None,
            api_token: None,
            proxy_auth: false,
            nested_layout: false,
            fika_installed: false,
            mock_fika: false,
            managed_container: None,
            headless_service: false,
            fika_client: None,
        }
    }

    /// Seed a user into the test database.
    pub fn with_user(mut self, username: &str, password: &str, role: &str) -> Self {
        self.users
            .push((username.to_string(), password.to_string(), role.to_string()));
        self
    }

    /// Seed an installed mod into the test database.
    pub fn with_mod(mut self, forge_id: i64, name: &str, version: &str) -> Self {
        self.mods
            .push((forge_id, name.to_string(), version.to_string()));
        self
    }

    /// Seed an invite code into the test database.
    pub fn with_invite(mut self, code: &str, expires_at: Option<&str>) -> Self {
        self.invites
            .push((code.to_string(), expires_at.map(String::from)));
        self
    }

    /// Set the external_url in the test config.
    pub fn with_external_url(mut self, url: &str) -> Self {
        self.external_url = Some(url.to_string());
        self
    }

    /// Use a pre-configured mock server (instead of creating a new one).
    pub fn with_mock_server(mut self, server: wiremock::MockServer) -> Self {
        self.mock_server = Some(server);
        self
    }

    /// Inject the real Fika client pointed at a mock HTTP backend.
    #[allow(dead_code)] // Only Fika-specific integration targets opt in.
    pub fn with_fika_client(mut self, client: spt_quartermaster::fika::client::FikaClient) -> Self {
        self.fika_client = Some(Arc::new(client));
        self
    }

    /// Set an API token for X-Quma-Token auth testing.
    pub fn with_api_token(mut self, token: &str) -> Self {
        self.api_token = Some(token.to_string());
        self
    }

    /// Enable proxy authentication with a deliberately unreachable test upstream.
    pub fn with_proxy_auth(mut self) -> Self {
        self.proxy_auth = true;
        self
    }

    pub fn with_nested_layout(mut self) -> Self {
        self.nested_layout = true;
        self
    }

    /// Enable the Fika feature flag for navigation and page fixture coverage.
    pub fn with_fika_installed(mut self) -> Self {
        self.fika_installed = true;
        self
    }

    pub fn with_mock_fika(mut self) -> Self {
        self.fika_installed = true;
        self.mock_fika = true;
        self
    }

    pub fn with_managed_container(mut self, name: &str) -> Self {
        self.managed_container = Some(name.to_owned());
        self
    }

    /// Opt in to a real service wired to the test process's disposable Docker socket.
    pub fn with_headless_service(mut self) -> Self {
        self.headless_service = true;
        self
    }

    /// Build the test app.
    pub async fn build(self) -> TestApp {
        // Create a temporary SPT directory structure
        let tmp_dir = TempDir::new().expect("failed to create temp dir");
        let dirs = if self.nested_layout {
            spt_quartermaster::dirs::QumaDirs::from_root(tmp_dir.path().to_path_buf())
        } else {
            spt_quartermaster::dirs::QumaDirs::from_legacy(tmp_dir.path().to_path_buf())
        };
        let spt_dir = dirs.spt_server.clone();

        // SPT directory structure
        std::fs::create_dir_all(spt_dir.join("SPT")).unwrap();
        std::fs::write(spt_dir.join("SPT/SPT.Server.exe"), b"").unwrap();
        std::fs::create_dir_all(spt_dir.join("SPT/SPT_Data/configs")).unwrap();
        std::fs::write(
            spt_dir.join("SPT/SPT_Data/configs/core.json"),
            r#"{"sptVersion":"3.10.0","compatibleTarkovVersion":"0.16.0.xxxxx"}"#,
        )
        .unwrap();
        std::fs::write(spt_dir.join("SPT/SPT.Server.deps.json"), "{}").unwrap();
        std::fs::create_dir_all(spt_dir.join("SPT/user/mods")).unwrap();
        std::fs::create_dir_all(spt_dir.join("SPT/user/profiles")).unwrap();
        std::fs::create_dir_all(spt_dir.join("BepInEx/plugins")).unwrap();

        // The publisher uses independent SQLite connections.
        let db = Database::open(&dirs.db_path()).expect("failed to create fixture DB");

        // Seed users
        for (username, password, role) in &self.users {
            let hashed = spt_quartermaster::web::auth::hash_password(password)
                .expect("failed to hash password");
            db.conn()
                .execute(
                    "INSERT INTO users (username, password_hash, role, disabled) VALUES (?, ?, ?, 0)",
                    rusqlite::params![username, hashed, role],
                )
                .expect("failed to insert user");
        }

        // Seed mods using the DB API
        for (forge_id, name, version) in &self.mods {
            db.insert_mod(
                Some(*forge_id),
                Some(1),
                name,
                None,
                version,
                "forge",
                None,
                None,
            )
            .expect("failed to insert mod");
        }

        // Seed invites
        for (code, expires_at) in &self.invites {
            db.create_invite(code, None, expires_at.as_deref(), Some(1))
                .expect("failed to insert invite");
        }

        // Start or reuse mock server
        let mock_server = match self.mock_server {
            Some(s) => s,
            None => wiremock::MockServer::start().await,
        };

        // Create ForgeClient pointing at mock server
        let forge =
            ForgeClient::with_base_url(mock_server.uri()).expect("failed to create ForgeClient");

        // Build a test config with known session secret
        let config = Config {
            session_secret: "test-session-secret-at-least-48-chars-long-abcdefgh".to_string(),
            tls_enabled: false,
            proxy_enabled: self.proxy_auth,
            proxy_auth: true,
            // Never discover or queue against a developer's live SPT server.
            server_port: Some(1),
            server_container: self.managed_container.clone(),
            external_url: self.external_url.clone(),
            ..Config::default()
        };

        // Write config file so handlers that reload config from disk can find it
        let config_path = dirs.root.join("quartermaster.toml");
        std::fs::write(
            &config_path,
            toml::to_string(&config).expect("failed to serialize config"),
        )
        .expect("failed to write config file");

        let session_key = Key::derive_from(config.session_secret.as_bytes());

        let (events_tx, _) =
            tokio::sync::broadcast::channel::<spt_quartermaster::web::sse::ServerEvent>(64);

        let proxy_client = reqwest::Client::builder()
            .danger_accept_invalid_certs(true)
            .timeout(std::time::Duration::from_secs(60))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .expect("failed to build proxy HTTP client");

        // Build AppState
        let db_arc = Arc::new(Mutex::new(db));
        let config_arc = Arc::new(parking_lot::RwLock::new(config.clone()));
        let log_level_counts = Arc::new(parking_lot::RwLock::new(
            db_arc.lock().log_counts_by_level().unwrap_or_default(),
        ));
        let container_mgr =
            (self.headless_service || self.managed_container.is_some()).then(|| {
                Arc::new(
                    spt_quartermaster::container::ContainerManager::new(
                        config.container_stop_timeout,
                    )
                    .unwrap(),
                )
            });
        let fika_client = self.fika_client.or_else(|| {
            self.mock_fika.then(|| {
                Arc::new(
                    spt_quartermaster::fika::client::FikaClient::new(
                        &mock_server.uri(),
                        "fixture-only".to_string(),
                    )
                    .unwrap(),
                )
            })
        });
        let headless_service = container_mgr
            .as_ref()
            .filter(|_| self.headless_service)
            .map(|mgr| {
                let states = Arc::new(tokio::sync::RwLock::new(Vec::new()));
                spt_quartermaster::headless::HeadlessService::new(
                    (**mgr).clone(),
                    config_arc.clone(),
                    config_path.clone(),
                    Arc::new(parking_lot::Mutex::new(())),
                    Arc::new(dirs.clone()),
                    db_arc.clone(),
                    Arc::new(std::sync::atomic::AtomicBool::new(false)),
                    states,
                    fika_client.clone(),
                    Arc::new(parking_lot::Mutex::new(())),
                    forge.clone(),
                    events_tx.clone(),
                )
            });
        let app_state = web::Data::new(AppState {
            db: db_arc.clone(),
            forge,
            github: spt_quartermaster::github::ReleaseClient::with_api_base(mock_server.uri()),
            config: config_arc.clone(),
            config_path,
            config_lock: Arc::new(parking_lot::Mutex::new(())),
            dirs: Arc::new(dirs.clone()),
            spt_info: SptInfo {
                root: spt_dir.clone(),
                spt_version: "3.10.0".to_string(),
                tarkov_version: "0.16.0.xxxxx".to_string(),
            },
            tasks: spt_quartermaster::web::tasks::TaskTracker::new(events_tx.clone()),
            update_cache: spt_quartermaster::web::update_cache::UpdateCache::new(300),
            events: events_tx,
            log_broadcast: Arc::new(spt_quartermaster::logging::LogBroadcast::new(1000)),
            reload_handles: Arc::new(spt_quartermaster::logging::init_reload_handles_only()),
            container_mgr,
            converging: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            fika_installed: self.fika_installed || fika_client.is_some(),
            fika_client,
            fika_config_lock: Arc::new(parking_lot::Mutex::new(())),
            headless_service,
            fika_items: Arc::new(parking_lot::Mutex::new(None)),
            svm: Arc::new(parking_lot::RwLock::new(None)),
            server_transition: Arc::new(parking_lot::Mutex::new(None)),
            game_data: Arc::new(GameData::load_empty()),
            proxy_metrics: ProxyMetrics::new(),
            proxy_client,
            integrity_cache: spt_quartermaster::web::integrity_cache::IntegrityCache::new(300),
            log_level_counts,
            convoy_publisher: web::Data::new(
                spt_quartermaster::convoy::publisher::Publisher::start(
                    dirs.clone(),
                    config_arc.clone(),
                    db_arc.clone(),
                )
                .unwrap(),
            ),
            config_mgmt: spt_quartermaster::config_mgmt::ConfigManager::new(&dirs),
            sse_connections: std::sync::atomic::AtomicUsize::new(0),
        });

        let api_token_state = Some(web::Data::new(
            spt_quartermaster::web::api_auth::ApiTokenState {
                token: self
                    .api_token
                    .unwrap_or_else(|| "dummy-token-for-testing".to_string()),
            },
        ));

        TestApp {
            db: db_arc,
            app_state,
            session_key,
            api_token_state,
            cookies: Vec::new(),
            governor: None,
            _tmp_dir: tmp_dir,
            _mock_server: mock_server,
        }
    }
}

impl Default for TestAppBuilder {
    fn default() -> Self {
        Self::new()
    }
}

/// Test app instance. Create via `TestAppBuilder`.
///
/// The tricky part: `init_service` returns an `impl Service` which can't be stored in a struct.
/// Solution: Store the components and recreate the service fresh each time via `service()`.
pub struct TestApp {
    /// Database handle for direct assertions
    pub db: Arc<Mutex<Database>>,
    pub(crate) app_state: web::Data<AppState>,
    pub(crate) session_key: Key,
    api_token_state: Option<web::Data<spt_quartermaster::web::api_auth::ApiTokenState>>,
    cookies: Vec<String>,
    governor: Option<GovernorConfig<PeerIpKeyExtractor, NoOpMiddleware>>,
    pub(crate) _tmp_dir: TempDir,
    pub(crate) _mock_server: wiremock::MockServer,
}

impl TestApp {
    pub fn dirs(&self) -> &spt_quartermaster::dirs::QumaDirs {
        &self.app_state.dirs
    }

    pub fn set_convoy_config(&self, convoy: Option<spt_quartermaster::config::ConvoyConfig>) {
        self.app_state.config.write().convoy = convoy;
    }

    pub fn enable_auto_drain(&self) {
        self.app_state.config.write().auto_drain_on_lifecycle = true;
    }

    pub fn set_proxy_auth(&self, enabled: bool) {
        self.app_state.config.write().proxy_auth = enabled;
    }

    /// Start a real tracked task so route tests can assert rendered task visibility.
    pub fn start_task(&self, action: &str, subject: &str, forge_mod_id: i64) -> u64 {
        self.app_state.tasks.start(action, subject, forge_mod_id)
    }

    #[allow(dead_code)] // Opt-in for the production-route cutover matrix.
    pub fn enable_fixture_governor(&mut self) {
        self.governor = Some(
            GovernorConfigBuilder::default()
                .seconds_per_request(60)
                .burst_size(8)
                .finish()
                .unwrap(),
        );
    }

    /// Opt-in browser fixture using the same routes and private state as Actix tests.
    #[allow(dead_code)]
    pub async fn serve_loopback(&self) -> (actix_web::dev::ServerHandle, u16) {
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let state = self.app_state.clone();
        let key = self.session_key.clone();
        let api = self.api_token_state.clone().unwrap();
        let server = actix_web::HttpServer::new(move || {
            App::new()
                .app_data(state.convoy_publisher.clone())
                .app_data(state.clone())
                .app_data(api.clone())
                .app_data(web::PayloadConfig::new(64 * 1024 * 1024))
                .wrap(middleware::NormalizePath::new(
                    middleware::TrailingSlash::MergeOnly,
                ))
                .configure(|cfg| configure_app(cfg, key.clone(), false, false, None, None))
        })
        .workers(1)
        .disable_signals()
        .listen(listener)
        .unwrap()
        .run();
        let handle = server.handle();
        actix_web::rt::spawn(server);
        (handle, port)
    }

    async fn make_service(
        &self,
    ) -> impl Service<actix_http::Request, Response = ServiceResponse, Error = actix_web::Error>
    {
        let app_state = self.app_state.clone();
        let session_key = self.session_key.clone();
        let api_token_state = self.api_token_state.clone().unwrap(); // always Some now
        test::init_service(
            App::new()
                .app_data(app_state.convoy_publisher.clone())
                .app_data(app_state)
                .app_data(api_token_state)
                .app_data(web::PayloadConfig::new(64 * 1024 * 1024))
                .wrap(middleware::NormalizePath::new(
                    middleware::TrailingSlash::MergeOnly,
                ))
                .configure(|cfg| {
                    configure_app(
                        cfg,
                        session_key,
                        false,
                        self.governor.is_some(),
                        self.governor.clone(),
                        self.governor.clone(),
                    )
                }),
        )
        .await
    }

    /// Send a request, handling middleware errors by converting them to error responses.
    async fn send(&mut self, mut req: actix_http::Request) -> ServiceResponse {
        if self.governor.is_some() && req.peer_addr().is_none() {
            req.head_mut().peer_addr = Some(std::net::SocketAddr::from(([127, 0, 0, 1], 49152)));
        }
        let service = self.make_service().await;
        let resp = match service.call(req).await {
            Ok(resp) => resp,
            Err(err) => {
                let response = err.error_response();
                ServiceResponse::new(
                    actix_web::test::TestRequest::default().to_http_request(),
                    response,
                )
            }
        };
        self.collect_cookies(&resp);
        resp
    }

    /// Send a raw request without automatic cookie handling. Useful for API token tests.
    pub async fn send_raw(&mut self, req: actix_http::Request) -> ServiceResponse {
        self.send(req).await
    }

    #[allow(dead_code)] // Used by the Convoy route test.
    pub async fn send_authenticated(&mut self, mut request: TestRequest) -> ServiceResponse {
        if !self.cookies.is_empty() {
            request = request.insert_header(("cookie", self.cookies.join("; ")));
        }
        self.send_raw(request.to_request()).await
    }

    /// Make a GET request with current cookies. Automatically saves response cookies.
    pub async fn get(&mut self, path: &str) -> ServiceResponse {
        let mut req = TestRequest::get().uri(path);
        if !self.cookies.is_empty() {
            req = req.insert_header(("cookie", self.cookies.join("; ")));
        }
        self.send(req.to_request()).await
    }

    /// Make a POST request with form-encoded body and current cookies.
    pub async fn post_form(&mut self, path: &str, body: &str) -> ServiceResponse {
        let mut req = TestRequest::post()
            .uri(path)
            .insert_header(("content-type", "application/x-www-form-urlencoded"));
        if !self.cookies.is_empty() {
            req = req.insert_header(("cookie", self.cookies.join("; ")));
        }
        self.send(req.set_payload(body.to_string()).to_request())
            .await
    }

    #[allow(dead_code)] // Explicit enhancement contract; post_form stays a genuine native POST.
    pub async fn post_form_hx(&mut self, path: &str, body: &str) -> ServiceResponse {
        self.send_authenticated(
            TestRequest::post()
                .uri(path)
                .insert_header(("content-type", "application/x-www-form-urlencoded"))
                .insert_header(("HX-Request", "true"))
                .set_payload(body.to_owned()),
        )
        .await
    }

    pub async fn post_json(&mut self, path: &str, body: &serde_json::Value) -> ServiceResponse {
        let mut req = TestRequest::post().uri(path);
        if !self.cookies.is_empty() {
            req = req.insert_header(("cookie", self.cookies.join("; ")));
        }
        self.send(req.set_json(body).to_request()).await
    }

    /// Extract and save cookies from a response, replacing existing cookies with the same name.
    fn collect_cookies(&mut self, resp: &ServiceResponse) {
        for header in resp.headers().get_all("set-cookie") {
            if let Ok(value) = header.to_str() {
                if let Some(cookie_part) = value.split(';').next() {
                    let name = cookie_part.split('=').next().unwrap_or("");
                    self.cookies.retain(|c| !c.starts_with(&format!("{name}=")));
                    self.cookies.push(cookie_part.to_string());
                }
            }
        }
    }

    /// Extract and save cookies from a response (public, for manual use).
    pub fn save_cookies(&mut self, resp: &ServiceResponse) {
        self.collect_cookies(resp);
    }

    /// Login as a user: GET login page, extract CSRF token, POST credentials, save cookies.
    /// Panics if login fails.
    pub async fn login_as(&mut self, username: &str, password: &str) {
        // GET login page
        let resp = self.get("/quma/login").await;
        assert!(
            resp.status().is_success(),
            "login page GET failed: {}",
            resp.status()
        );

        let body = test::read_body(resp).await;
        let body_str = std::str::from_utf8(&body).expect("invalid UTF-8 in response");

        // Extract CSRF token
        let csrf_token = extract_csrf_token(body_str).expect("no CSRF token found in login page");

        // POST login
        let form_body = format!(
            "username={}&password={}&csrf_token={}",
            urlencoding::encode(username),
            urlencoding::encode(password),
            urlencoding::encode(&csrf_token)
        );

        let resp = self.post_form("/quma/login", &form_body).await;

        // Expect redirect on success (303 to /quma/)
        assert!(
            resp.status().is_redirection(),
            "login POST failed: status={}, expected redirect",
            resp.status()
        );
    }

    /// GET a page and extract the CSRF token from the HTML.
    pub async fn csrf_token_from(&mut self, path: &str) -> String {
        let resp = self.get(path).await;
        assert!(resp.status().is_success(), "GET {} failed", path);

        let body = test::read_body(resp).await;
        let body_str = std::str::from_utf8(&body).expect("invalid UTF-8");
        extract_csrf_token(body_str).unwrap_or_else(|| panic!("no CSRF token found at {}", path))
    }

    /// Check if api_token_state is set (for debugging tests).
    #[allow(dead_code)]
    pub fn has_api_token(&self) -> bool {
        self.api_token_state.is_some()
    }
}

/// Extract CSRF token from HTML. Look for `name="csrf_token"` near `value="..."`.
pub fn extract_csrf_token(html: &str) -> Option<String> {
    // Simple regex-free approach: find 'name="csrf_token"', then find 'value="..."' nearby
    let csrf_input_start = html.find(r#"name="csrf_token""#)?;
    let search_window = &html[csrf_input_start..];
    let value_start = search_window.find(r#"value=""#)? + 7; // len("value=\"") = 7
    let value_end = search_window[value_start..].find('"')?;
    Some(search_window[value_start..value_start + value_end].to_string())
}
