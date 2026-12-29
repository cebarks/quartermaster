// Real config handlers with synthetic external observations only.
use super::*;
use crate::{config::Config, db::Database, dirs::QumaDirs};
use actix_session::SessionExt;
use actix_web::{body::to_bytes, http::StatusCode, test::TestRequest, HttpMessage, Responder};
use parking_lot::Mutex;
use std::{
    collections::HashMap,
    io::{self, ErrorKind},
    net::SocketAddr,
    path::{Path as FsPath, PathBuf},
    sync::{Arc, OnceLock},
};

const CONFIG_ACTION: &str = "/quma/mods/1/config/settings.json";
const RESTORE_ACTION: &str = "/quma/mods/1/config/settings.json/restore";
const HISTORY_PATH: &str = "user/mods/TestMod/config/settings.json";
const RELATIVE: &str = "SPT/user/mods/TestMod/config/settings.json";
const ENDPOINT: &str = "127.0.0.1:23456";
type Table = Result<Vec<u8>, ErrorKind>;

struct Evidence {
    target: PathBuf,
    mountinfo: Table,
    probe_error: Option<ErrorKind>,
    probes: Vec<SocketAddr>,
    preparations: usize,
}

fn evidence() -> &'static Mutex<HashMap<PathBuf, Evidence>> {
    static EVIDENCE: OnceLock<Mutex<HashMap<PathBuf, Evidence>>> = OnceLock::new();
    EVIDENCE.get_or_init(Mutex::default)
}

pub(super) fn mountinfo_for(target: &FsPath) -> Option<io::Result<Vec<u8>>> {
    evidence()
        .lock()
        .values()
        .find(|entry| {
            entry.target == target || entry.target.canonicalize().is_ok_and(|path| path == target)
        })
        .map(|entry| entry.mountinfo.clone().map_err(io::Error::from))
}

pub(super) fn probe_for(dirs: &QumaDirs, endpoint: SocketAddr) -> Option<io::Result<()>> {
    let mut entries = evidence().lock();
    let entry = entries.get_mut(&dirs.root)?;
    entry.probes.push(endpoint);
    Some(entry.probe_error.map_or(Ok(()), |kind| Err(kind.into())))
}

pub(super) fn record_preparation(dirs: &QumaDirs) {
    if let Some(entry) = evidence().lock().get_mut(&dirs.root) {
        entry.preparations += 1;
    }
}

fn encode_mount_path(path: &FsPath) -> String {
    path.to_str()
        .unwrap()
        .replace('\\', "\\134")
        .replace(' ', "\\040")
        .replace('\t', "\\011")
        .replace('\n', "\\012")
}

fn table_for(target: &FsPath, fs_type: &str) -> Table {
    let target = encode_mount_path(target);
    Ok(
        format!("1 0 0:1 / / rw - rootfs rootfs rw\n2 1 0:2 / {target} rw - {fs_type} source rw\n")
            .into_bytes(),
    )
}

struct Fixture {
    state: Data<AppState>,
    request: HttpRequest,
    session: Session,
    csrf: String,
    rev: String,
    _tmp: tempfile::TempDir,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        evidence().lock().remove(&self.state.dirs.root);
    }
}

impl Fixture {
    fn new(legacy: bool) -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("server with space\tand\\slash");
        std::fs::create_dir_all(&root).unwrap();
        let dirs = if legacy {
            QumaDirs::from_legacy(root)
        } else {
            QumaDirs::from_root(root)
        };
        let runtime = dirs.spt_server.join("SPT");
        std::fs::create_dir_all(runtime.join("SPT_Data/configs")).unwrap();
        std::fs::write(runtime.join("SPT.Server.deps.json"), "{}").unwrap();
        std::fs::create_dir_all(dirs.spt_runtime()).unwrap();
        for (path, content) in [
            (dirs.spt_server.join(RELATIVE), br#"{"value":0}"#.as_slice()),
            (
                dirs.mod_overlay().join(RELATIVE),
                br#"{"value":1}"#.as_slice(),
            ),
        ] {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, content).unwrap();
        }
        let db = Database::open(&dirs.db_path()).unwrap();
        let mod_id = db
            .insert_mod(
                Some(777),
                Some(1),
                "TestMod",
                None,
                "1.0.0",
                "forge",
                None,
                None,
            )
            .unwrap();
        assert_eq!(mod_id, 1);
        let hash = crate::spt::mods::compute_hash_public(br#"{"value":1}"#);
        db.insert_file(1, RELATIVE, Some(&hash), Some(11)).unwrap();
        let db = Arc::new(Mutex::new(db));
        let config = Config {
            server_container: None,
            server_host: Some("127.0.0.1".to_owned()),
            server_port: Some(23456),
            convoy: None,
            ..Config::default()
        };
        std::fs::write(dirs.config_path(), toml::to_string(&config).unwrap()).unwrap();
        let config = Arc::new(parking_lot::RwLock::new(config));
        let config_mgmt = crate::config_mgmt::ConfigManager::new(&dirs);
        config_mgmt
            .history
            .snapshot(
                FsPath::new(HISTORY_PATH),
                r#"{"value":0}"#,
                "admin",
                "original",
            )
            .unwrap();
        let rev = config_mgmt
            .history
            .history(FsPath::new(HISTORY_PATH))
            .unwrap()[0]
            .rev
            .clone();
        config_mgmt
            .history
            .snapshot(
                FsPath::new(HISTORY_PATH),
                r#"{"value":1}"#,
                "admin",
                "current",
            )
            .unwrap();
        let (events, _) = tokio::sync::broadcast::channel(16);
        let publisher =
            crate::convoy::publisher::Publisher::start(dirs.clone(), config.clone(), db.clone())
                .unwrap();
        let state = Data::new(AppState {
            db,
            // Construct clients but never start a listener or send a request.
            forge: crate::forge::client::ForgeClient::with_base_url("http://127.0.0.1:1".into())
                .unwrap(),
            github: crate::github::ReleaseClient::with_api_base("http://127.0.0.1:1".into()),
            config,
            config_path: dirs.config_path(),
            config_lock: Arc::new(Mutex::new(())),
            dirs: Arc::new(dirs.clone()),
            spt_info: crate::spt::detect::SptInfo {
                root: dirs.spt_server.clone(),
                spt_version: "4.0.0".into(),
                tarkov_version: "fixture".into(),
            },
            tasks: crate::web::tasks::TaskTracker::new(events.clone()),
            update_cache: crate::web::update_cache::UpdateCache::new(300),
            integrity_cache: crate::web::integrity_cache::IntegrityCache::new(300),
            events,
            log_broadcast: Arc::new(crate::logging::LogBroadcast::new(16)),
            reload_handles: Arc::new(crate::logging::init_reload_handles_only()),
            container_mgr: None,
            converging: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            fika_installed: false,
            svm: Arc::new(parking_lot::RwLock::new(None)),
            config_mgmt,
            server_transition: Arc::new(Mutex::new(None)),
            game_data: Arc::new(crate::spt::game_data::GameData::load_empty()),
            proxy_metrics: crate::web::proxy_metrics::ProxyMetrics::new(),
            proxy_client: reqwest::Client::new(),
            log_level_counts: Arc::new(parking_lot::RwLock::new(Default::default())),
            fika_client: None,
            fika_config_lock: Arc::new(Mutex::new(())),
            convoy_publisher: Data::new(publisher),
            fika_items: Arc::new(Mutex::new(None)),
            headless_service: None,
            sse_connections: std::sync::atomic::AtomicUsize::new(0),
        });
        evidence().lock().insert(
            dirs.root.clone(),
            Evidence {
                target: dirs.spt_runtime(),
                mountinfo: Ok(b"1 0 0:1 / / rw - rootfs rootfs rw\n".to_vec()),
                probe_error: Some(ErrorKind::ConnectionRefused),
                probes: Vec::new(),
                preparations: 0,
            },
        );
        let request = TestRequest::default().uri(CONFIG_ACTION).to_http_request();
        request.extensions_mut().insert(SessionUser {
            user_id: 1,
            username: "admin".into(),
            role_name: "admin".into(),
            role_display_name: "Admin".into(),
            permissions: [Permission::ModsConfigEdit].into_iter().collect(),
            has_password: true,
        });
        let session = request.get_session();
        let csrf = crate::web::csrf::get_or_create_token(&session);
        Self {
            state,
            request,
            session,
            csrf,
            rev,
            _tmp: tmp,
        }
    }

    fn config(&self, host: Option<&str>, port: Option<u16>, http: Option<&str>) {
        let mut config = self.state.config.write();
        config.server_host = host.map(str::to_owned);
        config.server_port = port;
        std::fs::write(&self.state.config_path, toml::to_string(&*config).unwrap()).unwrap();
        let path = self
            .state
            .dirs
            .spt_server
            .join("SPT/SPT_Data/configs/http.json");
        match http {
            Some(http) => std::fs::write(path, http).unwrap(),
            None => match std::fs::remove_file(path) {
                Ok(()) => {}
                Err(error) if error.kind() == ErrorKind::NotFound => {}
                Err(error) => panic!("remove fixture http.json: {error}"),
            },
        }
    }

    fn table(&self, mountinfo: Table) {
        evidence()
            .lock()
            .get_mut(&self.state.dirs.root)
            .unwrap()
            .mountinfo = mountinfo;
    }

    fn path(&self) -> Path<ConfigFilePath> {
        Path::from(ConfigFilePath {
            id: 1,
            file: "settings.json".into(),
        })
    }

    async fn page(&self, page: &str) -> String {
        let result = match page {
            "editor" => {
                config_editor(
                    self.state.clone(),
                    self.request.clone(),
                    self.session.clone(),
                    self.path(),
                )
                .await
            }
            "history" => {
                config_history(
                    self.state.clone(),
                    self.request.clone(),
                    self.session.clone(),
                    self.path(),
                )
                .await
            }
            "revision" => {
                config_history_view(
                    self.state.clone(),
                    self.request.clone(),
                    self.session.clone(),
                    self.path(),
                    Query(HistoryViewQuery {
                        rev: self.rev.clone(),
                    }),
                )
                .await
            }
            _ => unreachable!(),
        };
        let response = result.unwrap().respond_to(&self.request);
        assert_eq!(response.status(), StatusCode::OK);
        String::from_utf8(to_bytes(response.into_body()).await.unwrap().to_vec()).unwrap()
    }

    async fn post(&self, restore: bool) -> (StatusCode, String) {
        let result = if restore {
            config_restore(
                self.state.clone(),
                self.request.clone(),
                self.session.clone(),
                self.path(),
                Form(RestoreForm {
                    csrf_token: self.csrf.clone(),
                    rev: self.rev.clone(),
                }),
            )
            .await
        } else {
            config_save(
                self.state.clone(),
                self.request.clone(),
                self.session.clone(),
                self.path(),
                Form(SaveForm {
                    csrf_token: self.csrf.clone(),
                    content: r#"{"value":9}"#.into(),
                }),
            )
            .await
        };
        let response = result.unwrap_or_else(|error| error.error_response());
        let status = response.status();
        let body =
            String::from_utf8(to_bytes(response.into_body()).await.unwrap().to_vec()).unwrap();
        (status, body)
    }

    fn snapshot(&self) -> Snapshot {
        let dirs = &self.state.dirs;
        let db = self.state.db.lock();
        Snapshot {
            effective: std::fs::read(dirs.mod_overlay().join(RELATIVE)).unwrap(),
            installed: std::fs::read(dirs.spt_server.join(RELATIVE)).unwrap(),
            upper: std::fs::read(dirs.runtime_upper().join(RELATIVE)).ok(),
            history_worktree: std::fs::read(dirs.config_history_dir().join(HISTORY_PATH)).unwrap(),
            history: self.state.config_mgmt.history.history(FsPath::new(HISTORY_PATH)).unwrap().into_iter().map(|entry| entry.rev).collect(),
            tracked: db.conn().query_row("SELECT file_hash, file_size FROM installed_files WHERE mod_id = 1 AND file_path = ?1", [RELATIVE], |row| Ok((row.get(0)?, row.get(1)?))).unwrap(),
            publication: db.conn().query_row("SELECT revision, active_id, active_kind, boot_fence, (SELECT COUNT(*) FROM headless_publication_intents) FROM headless_publication WHERE id = 1", [], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?))).unwrap(),
            receipts: match std::fs::read_dir(dirs.headless_policy_publication_dir()) {
                Ok(entries) => {
                    let mut names: Vec<_> = entries.map(|entry| entry.unwrap().file_name()).collect();
                    names.sort();
                    Some(names)
                },
                Err(error) if error.kind() == ErrorKind::NotFound => None,
                Err(error) => panic!("read fixture publication receipts: {error}"),
            },
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
struct Snapshot {
    effective: Vec<u8>,
    installed: Vec<u8>,
    upper: Option<Vec<u8>>,
    history_worktree: Vec<u8>,
    history: Vec<String>,
    tracked: (Option<String>, Option<i64>),
    publication: (i64, Option<String>, Option<String>, Option<String>, i64),
    receipts: Option<Vec<std::ffi::OsString>>,
}

fn enabled_submits(html: &str, action: &str) -> usize {
    let action = format!("action=\"{action}\"");
    html.split("<form")
        .skip(1)
        .filter_map(|form| form.split_once("</form>"))
        .filter(|(form, _)| form.split('>').next().unwrap().contains(&action))
        .map(|(form, _)| {
            form.split("<button")
                .skip(1)
                .filter(|button| {
                    let tag = button.split('>').next().unwrap();
                    tag.contains("type=\"submit\"")
                        && !tag
                            .split_ascii_whitespace()
                            .any(|attr| attr == "disabled" || attr.starts_with("disabled="))
                })
                .count()
        })
        .sum()
}

async fn assert_admission(fixture: &Fixture, allowed: bool, expected_probe: Option<SocketAddr>) {
    let before = fixture.snapshot();
    let mut failures = Vec::new();
    // Gather every surface before asserting, so a red editor does not hide
    // whether either mutation actually crossed the unsafe admission boundary.
    for page in ["editor", "history", "revision"] {
        let html = fixture.page(page).await;
        let action = if page == "editor" {
            CONFIG_ACTION
        } else {
            RESTORE_ACTION
        };
        if (enabled_submits(&html, action) > 0) != allowed {
            failures.push(format!("{page}: enabled mutation controls != {allowed}"));
        }
        if page == "editor" && !allowed {
            let textarea = html
                .split("<textarea")
                .nth(1)
                .unwrap()
                .split('>')
                .next()
                .unwrap();
            if !textarea
                .split_ascii_whitespace()
                .any(|attr| attr == "readonly" || attr.starts_with("readonly="))
            {
                failures.push("editor: unsafe config textarea is writable".into());
            }
        }
        if fixture.snapshot() != before {
            failures.push(format!("{page}: GET mutated publication/config/history"));
        }
    }
    for restore in [false, true] {
        let (status, body) = fixture.post(restore).await;
        let expected = if allowed {
            StatusCode::SEE_OTHER
        } else {
            StatusCode::CONFLICT
        };
        if status != expected {
            failures.push(format!(
                "restore={restore}: expected {expected}, got {status}: {body}"
            ));
        }
        let after = fixture.snapshot();
        if !allowed && after != before {
            failures.push(format!("restore={restore}: denied mutation changed bytes/history/metadata/publication/receipts"));
        }
        if allowed {
            let expected = if restore {
                br#"{"value":0}"#.as_slice()
            } else {
                br#"{"value":9}"#.as_slice()
            };
            if after.effective != expected
                || after.installed != before.installed
                || after.upper != before.upper
            {
                failures.push(format!(
                    "restore={restore}: admitted mutation used the wrong layer or content"
                ));
            }
        } else if status == StatusCode::CONFLICT {
            let body = body.to_ascii_lowercase();
            if !["layered", "unmount", "local"]
                .iter()
                .all(|word| body.contains(word))
            {
                failures.push(format!(
                    "restore={restore}: conflict lacks unmanaged recovery guidance: {body}"
                ));
            }
        }
    }
    let entries = evidence().lock();
    let entry = entries.get(&fixture.state.dirs.root).unwrap();
    match expected_probe {
        None if !entry.probes.is_empty() => failures.push(format!(
            "unsafe evidence attempted TCP probes: {:?}",
            entry.probes
        )),
        Some(endpoint)
            if entry.probes.len() < 5 || entry.probes.iter().any(|probe| *probe != endpoint) =>
        {
            failures.push(format!(
                "expected only proven endpoint {endpoint}, got {:?}",
                entry.probes
            ))
        }
        _ => {}
    }
    let expected_preparations = if allowed { 2 } else { 0 };
    if entry.preparations != expected_preparations {
        failures.push(format!(
            "expected {expected_preparations} preparations, got {}",
            entry.preparations
        ));
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

macro_rules! mounted_case {
    ($name:ident, $fs_type:expr, $child:expr) => {
        #[actix_web::test]
        async fn $name() {
            let fixture = Fixture::new(false);
            let merged = fixture.state.dirs.spt_runtime();
            let actual = fixture.state.dirs.root.join("canonical runtime");
            std::fs::rename(&merged, &actual).unwrap();
            std::os::unix::fs::symlink(&actual, &merged).unwrap();
            let mut target = merged.canonicalize().unwrap();
            if $child {
                target = target.join("nested bind");
            }
            fixture.table(table_for(&target, $fs_type));
            assert_admission(&fixture, false, None).await;
        }
    };
}

mounted_case!(
    b1_review_strict_fuse_mount_refuses_ui_and_post,
    "fuse.fuse-overlayfs",
    false
);
// A bind mount is reported with the backing filesystem, not fs type "bind".
mounted_case!(
    b1_review_strict_bind_mount_refuses_ui_and_post,
    "ext4",
    false
);
mounted_case!(
    b1_review_strict_kernel_overlay_refuses_ui_and_post,
    "overlay",
    false
);
mounted_case!(
    b1_review_strict_other_mount_refuses_ui_and_post,
    "unknown-filesystem",
    false
);
mounted_case!(
    b1_review_strict_descendant_bind_mount_refuses_ui_and_post,
    "ext4",
    true
);

macro_rules! unknown_table_case {
    ($name:ident, $mountinfo:expr) => {
        #[actix_web::test]
        async fn $name() {
            let fixture = Fixture::new(false);
            fixture.table($mountinfo);
            assert_admission(&fixture, false, None).await;
        }
    };
}

#[actix_web::test]
async fn b1_review_strict_missing_runtime_cannot_prove_unmounted_for_ui_or_post() {
    let fixture = Fixture::new(false);
    std::fs::remove_dir(fixture.state.dirs.spt_runtime()).unwrap();
    assert_admission(&fixture, false, None).await;
}

unknown_table_case!(
    b1_review_strict_empty_table_refuses_ui_and_post,
    Ok(Vec::new())
);
unknown_table_case!(
    b1_review_strict_whitespace_table_refuses_ui_and_post,
    Ok(b" \t\n".to_vec())
);
unknown_table_case!(
    b1_review_strict_malformed_table_refuses_ui_and_post,
    Ok(b"not mountinfo\n".to_vec())
);
unknown_table_case!(
    b1_review_strict_incomplete_table_refuses_ui_and_post,
    Ok(b"2 1 0:2 / /unrelated rw - ext4\n".to_vec())
);
unknown_table_case!(
    b1_review_strict_bad_escape_table_refuses_ui_and_post,
    Ok(b"2 1 0:2 / /bad\\999path rw - ext4 source rw\n".to_vec())
);
unknown_table_case!(
    b1_review_strict_unreadable_table_refuses_ui_and_post,
    Err(ErrorKind::PermissionDenied)
);
unknown_table_case!(
    b1_review_strict_missing_table_refuses_ui_and_post,
    Err(ErrorKind::NotFound)
);

macro_rules! endpoint_case {
    ($name:ident, $host:expr, $port:expr, $http:expr) => {
        #[actix_web::test]
        async fn $name() {
            let fixture = Fixture::new(false);
            fixture.config($host, $port, $http);
            assert_admission(&fixture, false, None).await;
        }
    };
}

endpoint_case!(
    b1_review_strict_missing_http_refuses_ui_and_post_without_probe,
    None,
    None,
    None
);
endpoint_case!(
    b1_review_strict_malformed_http_refuses_ui_and_post_without_probe,
    None,
    None,
    Some("{")
);
endpoint_case!(
    b1_review_strict_empty_http_refuses_ui_and_post_without_probe,
    None,
    None,
    Some("{}")
);
endpoint_case!(
    b1_review_strict_http_host_only_refuses_ui_and_post_without_probe,
    None,
    None,
    Some(r#"{"ip":"127.0.0.1"}"#)
);
endpoint_case!(
    b1_review_strict_http_port_only_refuses_ui_and_post_without_probe,
    None,
    None,
    Some(r#"{"port":23456}"#)
);
endpoint_case!(
    b1_review_strict_explicit_host_only_refuses_ui_and_post_without_probe,
    Some("127.0.0.1"),
    None,
    None
);
endpoint_case!(
    b1_review_strict_explicit_port_only_refuses_ui_and_post_without_probe,
    None,
    Some(23456),
    None
);
endpoint_case!(
    b1_review_strict_partial_override_bad_http_refuses_ui_and_post_without_probe,
    Some("127.0.0.1"),
    None,
    Some("{")
);
endpoint_case!(
    b1_review_strict_partial_port_override_bad_http_refuses_ui_and_post_without_probe,
    None,
    Some(23456),
    Some("{")
);
endpoint_case!(
    b1_review_strict_http_null_host_refuses_ui_and_post_without_probe,
    None,
    None,
    Some(r#"{"ip":null,"port":23456}"#)
);
endpoint_case!(
    b1_review_strict_http_wrong_host_type_refuses_ui_and_post_without_probe,
    None,
    None,
    Some(r#"{"ip":127,"port":23456}"#)
);
endpoint_case!(
    b1_review_strict_http_null_port_refuses_ui_and_post_without_probe,
    None,
    None,
    Some(r#"{"ip":"127.0.0.1","port":null}"#)
);
endpoint_case!(
    b1_review_strict_http_string_port_refuses_ui_and_post_without_probe,
    None,
    None,
    Some(r#"{"ip":"127.0.0.1","port":"23456"}"#)
);
endpoint_case!(
    b1_review_strict_http_negative_port_refuses_ui_and_post_without_probe,
    None,
    None,
    Some(r#"{"ip":"127.0.0.1","port":-1}"#)
);
endpoint_case!(
    b1_review_strict_http_out_of_range_port_refuses_ui_and_post_without_probe,
    None,
    None,
    Some(r#"{"ip":"127.0.0.1","port":65536}"#)
);
endpoint_case!(
    b1_review_strict_http_zero_port_refuses_ui_and_post_without_probe,
    None,
    None,
    Some(r#"{"ip":"127.0.0.1","port":0}"#)
);
endpoint_case!(
    b1_review_strict_explicit_zero_port_refuses_ui_and_post_without_probe,
    Some("127.0.0.1"),
    Some(0),
    Some(r#"{"ip":"127.0.0.1","port":23456}"#)
);
endpoint_case!(
    b1_review_strict_empty_host_refuses_ui_and_post_without_probe,
    Some(""),
    Some(23456),
    None
);
endpoint_case!(
    b1_review_strict_hostname_refuses_ui_and_post_without_probe,
    Some("localhost"),
    Some(23456),
    None
);
endpoint_case!(
    b1_review_strict_remote_host_refuses_ui_and_post_without_probe,
    Some("192.0.2.1"),
    Some(23456),
    None
);
endpoint_case!(
    b1_review_strict_wildcard_v4_refuses_ui_and_post_without_probe,
    Some("0.0.0.0"),
    Some(23456),
    None
);
endpoint_case!(
    b1_review_strict_wildcard_v6_refuses_ui_and_post_without_probe,
    Some("::"),
    Some(23456),
    None
);
endpoint_case!(
    b1_review_strict_http_empty_host_refuses_ui_and_post_without_probe,
    None,
    None,
    Some(r#"{"ip":"","port":23456}"#)
);
endpoint_case!(
    b1_review_strict_http_remote_host_refuses_ui_and_post_without_probe,
    None,
    None,
    Some(r#"{"ip":"192.0.2.1","port":23456}"#)
);
endpoint_case!(
    b1_review_strict_http_wildcard_host_refuses_ui_and_post_without_probe,
    None,
    None,
    Some(r#"{"ip":"0.0.0.0","port":23456}"#)
);
endpoint_case!(
    b1_review_strict_bad_override_does_not_fall_back_to_valid_http,
    Some("bad host"),
    Some(23456),
    Some(r#"{"ip":"127.0.0.1","port":23456}"#)
);

#[actix_web::test]
async fn b1_review_strict_unreadable_http_evidence_refuses_ui_and_post_without_probe() {
    let fixture = Fixture::new(false);
    fixture.config(None, None, None);
    // A directory fails read_to_string even when the test runner is root.
    std::fs::create_dir(
        fixture
            .state
            .dirs
            .spt_server
            .join("SPT/SPT_Data/configs/http.json"),
    )
    .unwrap();
    assert_admission(&fixture, false, None).await;
}

#[actix_web::test]
async fn b1_review_strict_complete_explicit_endpoint_refusal_allows_ui_and_post() {
    let fixture = Fixture::new(false);
    assert_admission(&fixture, true, Some(ENDPOINT.parse().unwrap())).await;
}

#[actix_web::test]
async fn b1_review_strict_unmounted_runtime_alias_preserves_canonicalization() {
    let fixture = Fixture::new(false);
    let merged = fixture.state.dirs.spt_runtime();
    let actual = fixture.state.dirs.root.join("canonical runtime");
    std::fs::rename(&merged, &actual).unwrap();
    std::os::unix::fs::symlink(&actual, &merged).unwrap();
    assert_admission(&fixture, true, Some(ENDPOINT.parse().unwrap())).await;
}

#[actix_web::test]
async fn b1_review_strict_sibling_mount_is_not_a_runtime_descendant() {
    let fixture = Fixture::new(false);
    let target = fixture.state.dirs.spt_runtime().canonicalize().unwrap();
    fixture.table(table_for(
        &target.with_file_name("spt-server-sibling"),
        "ext4",
    ));
    assert_admission(&fixture, true, Some(ENDPOINT.parse().unwrap())).await;
}

#[actix_web::test]
async fn b1_review_strict_complete_http_endpoint_refusal_allows_ui_and_post() {
    let fixture = Fixture::new(false);
    fixture.config(None, None, Some(r#"{"ip":"127.0.0.1","port":23456}"#));
    assert_admission(&fixture, true, Some(ENDPOINT.parse().unwrap())).await;
}

#[actix_web::test]
async fn b1_review_strict_complete_explicit_endpoint_ignores_irrelevant_bad_http() {
    let fixture = Fixture::new(false);
    fixture.config(Some("127.0.0.1"), Some(23456), Some("{"));
    assert_admission(&fixture, true, Some(ENDPOINT.parse().unwrap())).await;
}

#[actix_web::test]
async fn b1_review_strict_explicit_endpoint_overrides_remote_http_without_contact() {
    let fixture = Fixture::new(false);
    fixture.config(
        Some("127.0.0.1"),
        Some(23456),
        Some(r#"{"ip":"192.0.2.1","port":6969}"#),
    );
    assert_admission(&fixture, true, Some(ENDPOINT.parse().unwrap())).await;
}

#[actix_web::test]
async fn b1_review_strict_explicit_host_overrides_http_host_with_evidenced_port() {
    let fixture = Fixture::new(false);
    fixture.config(
        Some("::1"),
        None,
        Some(r#"{"ip":"127.0.0.1","port":23456}"#),
    );
    assert_admission(&fixture, true, Some("[::1]:23456".parse().unwrap())).await;
}

#[actix_web::test]
async fn b1_review_strict_explicit_port_overrides_http_port_with_evidenced_host() {
    let fixture = Fixture::new(false);
    fixture.config(None, Some(23456), Some(r#"{"ip":"127.0.0.1","port":6969}"#));
    assert_admission(&fixture, true, Some(ENDPOINT.parse().unwrap())).await;
}

#[actix_web::test]
async fn b1_review_strict_complete_ipv6_loopback_refusal_allows_ui_and_post() {
    let fixture = Fixture::new(false);
    fixture.config(Some("::1"), Some(23456), None);
    assert_admission(&fixture, true, Some("[::1]:23456".parse().unwrap())).await;
}

#[actix_web::test]
async fn b1_review_strict_flat_install_refuses_ui_and_post_before_probe() {
    let fixture = Fixture::new(true);
    assert_admission(&fixture, false, None).await;
}

macro_rules! probe_case {
    ($name:ident, $outcome:expr) => {
        #[actix_web::test]
        async fn $name() {
            let fixture = Fixture::new(false);
            evidence()
                .lock()
                .get_mut(&fixture.state.dirs.root)
                .unwrap()
                .probe_error = $outcome;
            assert_admission(&fixture, false, Some(ENDPOINT.parse().unwrap())).await;
        }
    };
}

probe_case!(
    b1_review_strict_accepted_connection_refuses_ui_and_post,
    None
);
probe_case!(
    b1_review_strict_timeout_refuses_ui_and_post,
    Some(ErrorKind::TimedOut)
);
probe_case!(
    b1_review_strict_reset_refuses_ui_and_post,
    Some(ErrorKind::ConnectionReset)
);
