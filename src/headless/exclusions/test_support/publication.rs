//! Independently declared layered publication vectors for ordinary stopped starts.
pub(super) mod cold;
pub(super) mod filtered;
pub(super) mod manifest;
pub(super) mod namespace;
pub(super) mod ownership;
use super::Fixture;
use crate::{
    dirs::QumaDirs,
    headless::exclusions::{lifecycle, PolicyOperationGuard, PolicySnapshot},
};
pub(crate) use filtered::run_filtered_matrix;
pub(crate) use manifest::run_manifest_matrix;
pub(crate) use namespace::run_namespace_matrix;
pub(crate) use ownership::run_ownership_matrix;
use sha2::Digest;
use std::{
    collections::BTreeMap,
    io::{Read, Write},
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc, Mutex,
    },
};

const VALID: &str = "[{\"ModPath\":\"user/mods/LayerProbe\",\"FileName\":\"layer.bundle\",\"Crc\":3548996088,\"Size\":15}]";
const MISSING_SIZE: &str =
    "[{\"ModPath\":\"user/mods/LayerProbe\",\"FileName\":\"layer.bundle\",\"Crc\":3548996088}]";
const INVENTORY: &str = "75fa10f9179569063629f4ce29020bf1b39e34ac204b97f77762c77ec7278a69";
const OUTPUT: [(&str, &str, &str); 7] = [
    (
        "BepInEx/config/publication-default.cfg",
        "runtime-default\n",
        "b2caa51f6963159b4f5330dc8b02584c98efedd380d31d07a097e3f1e518865b",
    ),
    (
        "BepInEx/patchers/LayerProbe.dll",
        "runtime-patcher\n",
        "4356cfc947b8b50d858b13353f1173890722b1336a3438525f419f9e64dc7089",
    ),
    (
        "BepInEx/plugins/BaseOnly.dll",
        "base-only\n",
        "5975e357ef8331a9d86082f1cf445a05b4200fdd0d621aecfd4ee8cba3a5059f",
    ),
    (
        "BepInEx/plugins/ModWins.dll",
        "mod-plugin-override\n",
        "f6dd23529da7011f386d0c3a78c490631865dc247ff928ee9bb87bb80152d0a1",
    ),
    (
        "BepInEx/plugins/OverlayOpaque/RuntimeVisible.dll",
        "runtime-visible\n",
        "f0c695f9750be008477f8266f81f35f78716727d444cf1c5c784294c97deea17",
    ),
    (
        "BepInEx/plugins/OverlayPrecedence.dll",
        "runtime-plugin\n",
        "4d567d80504059e231bfd8083e2fde8a54fd9e190cbb13ae2557a06b14f3aa99",
    ),
    (
        "SPT_Runtime/user/cache/bundles/D38961F8/layer.bundle",
        "runtime-bundle\n",
        "80b4c76873c5785f63d9af3ee7760d65b1e7f659d84b59d14aa21adc625957e6",
    ),
];
const HIDDEN: [&str; 5] = [
    "BepInEx/plugins/Hidden.dll",
    "BepInEx/plugins/OverlayOpaque/BaseHidden.dll",
    "BepInEx/plugins/OverlayOpaque/ModHidden.dll",
    "BepInEx/plugins/.wh.Hidden.dll",
    "BepInEx/plugins/OverlayOpaque/.wh..wh..opq",
];
const PRESERVED: [(&str, &[u8]); 6] = [
    (
        "BepInEx/config/com.fika.core.cfg",
        b"[Network]\nUDPPort = 9201\n",
    ),
    ("BepInEx/config/personal.cfg", b"custom settings\n"),
    ("user/profiles/profile.json", b"profile data\n"),
    ("wine-prefix/user.reg", b"wine data\n"),
    ("unrelated/private.txt", b"private sentinel\n"),
    ("spt-server/shared-publication.txt", b"shared sentinel\n"),
];

fn preserved_path(d: &QumaDirs, name: &str) -> PathBuf {
    match name {
        "wine-prefix/user.reg" => d.headless_overlay(1).join(name),
        "unrelated/private.txt" | "spt-server/shared-publication.txt" => d.root.join(name),
        _ => d.headless_upper(1).join(name),
    }
}
pub(crate) fn seed(d: &QumaDirs) {
    let base = &d.spt_server;
    let mod_root = d.mod_overlay();
    let runtime = d.runtime_upper();
    for (root, files) in [
        (
            base.as_path(),
            vec![
                ("BepInEx/plugins/OverlayPrecedence.dll", "base-plugin\n"),
                ("BepInEx/patchers/LayerProbe.dll", "base-patcher\n"),
                ("BepInEx/config/publication-default.cfg", "base-default\n"),
                (
                    "SPT_Runtime/user/mods/LayerProbe/bundles/layer.bundle",
                    "base-bundle\n",
                ),
                ("BepInEx/plugins/ModWins.dll", "base-mod-override\n"),
                ("BepInEx/plugins/BaseOnly.dll", "base-only\n"),
                ("BepInEx/plugins/Hidden.dll", "base-hidden\n"),
                (
                    "BepInEx/plugins/OverlayOpaque/BaseHidden.dll",
                    "base-hidden-opaque\n",
                ),
            ],
        ),
        (
            mod_root.as_path(),
            vec![
                ("BepInEx/plugins/OverlayPrecedence.dll", "mod-plugin\n"),
                ("BepInEx/patchers/LayerProbe.dll", "mod-patcher\n"),
                ("BepInEx/config/publication-default.cfg", "mod-default\n"),
                (
                    "SPT_Runtime/user/mods/LayerProbe/bundles/layer.bundle",
                    "mod-bundle\n",
                ),
                ("BepInEx/plugins/ModWins.dll", "mod-plugin-override\n"),
                ("BepInEx/plugins/Hidden.dll", "mod-hidden\n"),
                (
                    "BepInEx/plugins/OverlayOpaque/ModHidden.dll",
                    "mod-hidden-opaque\n",
                ),
            ],
        ),
        (
            runtime.as_path(),
            vec![
                ("BepInEx/plugins/OverlayPrecedence.dll", "runtime-plugin\n"),
                ("BepInEx/patchers/LayerProbe.dll", "runtime-patcher\n"),
                (
                    "BepInEx/config/publication-default.cfg",
                    "runtime-default\n",
                ),
                (
                    "SPT_Runtime/user/mods/LayerProbe/bundles/layer.bundle",
                    "runtime-bundle\n",
                ),
                ("BepInEx/plugins/.wh.Hidden.dll", ""),
                ("BepInEx/plugins/OverlayOpaque/.wh..wh..opq", ""),
                (
                    "BepInEx/plugins/OverlayOpaque/RuntimeVisible.dll",
                    "runtime-visible\n",
                ),
            ],
        ),
    ] {
        for (name, bytes) in files {
            let p = root.join(name);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, bytes).unwrap();
        }
    }
    // The layered reader resolves the actual runtime upper from this directory.
    for (name, bytes) in PRESERVED {
        let p = preserved_path(d, name);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, bytes).unwrap();
    }
    let marker = d.spt_server.join("SPT_Runtime/SPT.Server.deps.json");
    std::fs::create_dir_all(marker.parent().unwrap()).unwrap();
    std::fs::write(marker, b"{}").unwrap();
}

const NESTED_SOURCE: &str = "SPT_Runtime/user/mods/Example/bundles/assets/example.bundle";
const NESTED_DESTINATION: &str = "SPT_Runtime/user/cache/bundles/A57B32FD/assets/example.bundle";
const NESTED_MANIFEST: &str = r#"[{"ModPath":"user/mods/Example","FileName":"assets/example.bundle","Crc":2776314621,"Size":6}]"#;

const NESTED_PLUGIN: &str = "BepInEx/plugins/NestedProbe.dll";

fn materialization_token(file: &std::fs::File) -> String {
    use std::os::fd::AsRawFd;
    let mut token = [0u8; 128];
    // SAFETY: live fixture descriptor and writable buffer; the attribute name is static.
    let length = unsafe {
        libc::fgetxattr(
            file.as_raw_fd(),
            c"user.quma.materialization.v1".as_ptr(),
            token.as_mut_ptr().cast(),
            token.len(),
        )
    };
    assert_eq!(length, 67, "missing file-attached creation token");
    std::str::from_utf8(&token[..length as usize])
        .unwrap()
        .into()
}

pub(super) fn assert_nested_request_time(d: &QumaDirs, owned_update: Option<bool>) {
    let upper = d.headless_upper(1);
    let path = upper.join(NESTED_DESTINATION);
    let bytes = std::fs::read(&path).unwrap();
    assert_eq!(bytes, b"bundle");
    let receipt: serde_json::Value = serde_json::from_slice(
        &std::fs::read(d.root.join("headless-policy/client-1/preparation.json")).unwrap(),
    )
    .unwrap();
    let metadata = std::fs::metadata(&upper).unwrap();
    assert_eq!(receipt["version"], 2);
    assert_eq!(receipt["upper_dev"], metadata.dev());
    assert_eq!(receipt["upper_ino"], metadata.ino());
    assert_eq!(
        receipt["files"][NESTED_DESTINATION]["digest"],
        format!("{:x}", sha2::Sha256::digest(&bytes))
    );
    assert_eq!(receipt["files"][NESTED_DESTINATION]["size"], 6);
    assert_eq!(
        receipt["files"].as_object().unwrap().len(),
        if owned_update.is_some() { 2 } else { 1 }
    );
    let journal: serde_json::Value = serde_json::from_slice(
        &std::fs::read(d.root.join("headless-policy/client-1/journal.json")).unwrap(),
    )
    .unwrap();
    let Some(updated) = owned_update else {
        assert_eq!(journal["version"], 3);
        return;
    };
    assert_eq!(journal["version"], 4);
    assert_eq!(journal["materializations"]["version"], 1);
    let files = journal["materializations"]["files"].as_object().unwrap();
    assert_eq!(
        files.len(),
        1,
        "bundle cache must not acquire plugin ownership"
    );
    let expected = if updated {
        b"second-plugin".as_slice()
    } else {
        b"first-plugin".as_slice()
    };
    let file = std::fs::File::open(upper.join(NESTED_PLUGIN)).unwrap();
    assert_eq!(std::fs::read(upper.join(NESTED_PLUGIN)).unwrap(), expected);
    let metadata = file.metadata().unwrap();
    let hash = format!("{:x}", sha2::Sha256::digest(expected));
    let proof = &files[NESTED_PLUGIN];
    assert_eq!(proof["dev"], metadata.dev());
    assert_eq!(proof["ino"], metadata.ino());
    assert_eq!(proof["size"], expected.len());
    assert_eq!(proof["sha256"], hash);
    assert_eq!(receipt["files"][NESTED_PLUGIN]["digest"], hash);
    assert_eq!(receipt["files"][NESTED_PLUGIN]["size"], expected.len());
    assert_eq!(metadata.nlink(), 1);
    assert_eq!(proof["token"], materialization_token(&file));
    assert!(crate::server_transition::TransitionGuard::try_acquire(d).is_err());
    assert!(PolicyOperationGuard::acquire(d, 1).is_err());
}

pub(super) fn assert_request_time(d: &QumaDirs) {
    assert_request_time_with_filter(d, false, None);
}

pub(super) fn assert_filtered_request_time(d: &QumaDirs) {
    filtered::assert_policy(d);
    assert_request_time_with_filter(d, true, None);
}

fn assert_request_time_with_filter(d: &QumaDirs, filtered: bool, cold_udp: Option<&[u8]>) {
    let upper = d.headless_upper(1);
    let journal: serde_json::Value = serde_json::from_slice(
        &std::fs::read(d.root.join("headless-policy/client-1/journal.json")).unwrap(),
    )
    .unwrap();
    assert!(
        matches!(journal["version"].as_u64(), Some(3 | 4)),
        "missing owned journal v3"
    );
    let receipt_bytes = std::fs::read(d.root.join("headless-policy/client-1/preparation.json"))
        .expect("missing current receipt at /start");
    let receipt: serde_json::Value = serde_json::from_slice(&receipt_bytes).unwrap();
    let m = std::fs::metadata(&upper).unwrap();
    assert_eq!(receipt["version"], 2);
    if cold_udp.is_some() {
        assert_eq!(receipt["inventory"], cold::expected_inventory());
    } else {
        assert_eq!(receipt["inventory"], INVENTORY);
    }
    assert_eq!(receipt["upper_dev"], m.dev());
    assert_eq!(receipt["upper_ino"], m.ino());
    let entries = receipt["files"].as_object().unwrap();
    let mut expected: BTreeMap<_, _> = OUTPUT
        .iter()
        .filter(|(p, _, _)| !filtered || *p != "BepInEx/plugins/BaseOnly.dll")
        .map(|(p, _, _)| (*p, ()))
        .collect();
    if cold_udp.is_some() {
        expected.insert("EscapeFromTarkov_Data/Managed/ModDependency.dll", ());
    }
    assert_eq!(entries.len(), expected.len());
    assert_eq!(
        entries.keys().map(String::as_str).collect::<Vec<_>>(),
        expected.keys().copied().collect::<Vec<_>>()
    );
    for (name, bytes, hash) in OUTPUT {
        if filtered && name == "BepInEx/plugins/BaseOnly.dll" {
            assert!(!upper.join(name).exists(), "excluded private target");
            assert!(
                !d.headless_base.join(name).exists(),
                "excluded lower target"
            );
            assert_eq!(
                std::fs::read(d.spt_server.join(name)).unwrap(),
                bytes.as_bytes(),
                "shared source changed"
            );
            assert_eq!(
                format!("{:x}", sha2::Sha256::digest(bytes.as_bytes())),
                hash
            );
            continue;
        }
        let path = upper.join(name);
        let meta = std::fs::symlink_metadata(&path).unwrap();
        assert!(
            meta.is_file() && !meta.file_type().is_symlink(),
            "nonfile {name}"
        );
        let actual = std::fs::read(&path).unwrap();
        assert_eq!(actual, bytes.as_bytes(), "payload {name}");
        assert_eq!(actual.len(), bytes.len());
        assert_eq!(format!("{:x}", sha2::Sha256::digest(&actual)), hash);
        assert_eq!(entries[name]["digest"], hash);
        assert_eq!(entries[name]["size"], bytes.len());
        assert_eq!(entries[name]["dev"], meta.dev());
        assert_eq!(entries[name]["ino"], meta.ino());
        let mut sampled = sha2::Sha256::new();
        for _ in 0..2 {
            sampled.update(0u64.to_le_bytes());
            sampled.update(&actual);
        }
        assert_eq!(entries[name]["sample"], format!("{:x}", sampled.finalize()));
        assert_eq!(entries[name]["mtime"], meta.mtime());
        assert_eq!(entries[name]["mtime_nsec"], meta.mtime_nsec());
        assert_eq!(entries[name]["ctime"], meta.ctime());
        assert_eq!(entries[name]["ctime_nsec"], meta.ctime_nsec());
    }
    let mut found = BTreeMap::new();
    let mut roots = vec![
        upper.join("BepInEx/plugins"),
        upper.join("BepInEx/patchers"),
        upper.join("BepInEx/config"),
        upper.join("SPT_Runtime/user/cache/bundles"),
    ];
    if cold_udp.is_some() {
        roots.push(upper.join("EscapeFromTarkov_Data/Managed"));
    }
    for root in roots {
        fn visit(base: &Path, current: &Path, found: &mut BTreeMap<String, ()>) {
            for entry in std::fs::read_dir(current).unwrap() {
                let p = entry.unwrap().path();
                let meta = std::fs::symlink_metadata(&p).unwrap();
                assert!(!meta.file_type().is_symlink());
                if meta.is_dir() {
                    visit(base, &p, found);
                } else {
                    assert!(meta.is_file());
                    found.insert(
                        p.strip_prefix(base).unwrap().to_str().unwrap().to_owned(),
                        (),
                    );
                }
            }
        }
        visit(&upper, &root, &mut found);
    }
    for (name, _) in PRESERVED.iter().take(2) {
        found.remove(*name);
    }
    assert_eq!(
        found.keys().map(String::as_str).collect::<Vec<_>>(),
        expected.keys().copied().collect::<Vec<_>>(),
        "extra or missing published payload"
    );
    for name in HIDDEN {
        assert!(
            !upper.join(name).exists(),
            "hidden/whiteout artifact {name}"
        );
    }
    for (name, bytes) in PRESERVED {
        if name == "BepInEx/config/com.fika.core.cfg" && cold_udp == Some(b"".as_slice()) {
            assert!(
                !preserved_path(d, name).exists(),
                "cold first start already configured"
            );
            continue;
        }
        let cold_wine = if cold_udp.is_some() && name == "wine-prefix/user.reg" {
            Some(std::fs::read(d.root.join("cold-wine-baseline")).unwrap())
        } else {
            None
        };
        let bytes = if let Some(ref baseline) = cold_wine {
            baseline.as_slice()
        } else if name == "BepInEx/config/com.fika.core.cfg" {
            cold_udp.unwrap_or(bytes)
        } else {
            bytes
        };
        assert_eq!(
            std::fs::read(preserved_path(d, name)).unwrap(),
            bytes,
            "preservation {name}"
        );
    }
    assert_eq!(
        std::fs::read(d.root.join("queue/queued.txt")).unwrap(),
        b"queued sentinel\n"
    );
    println!("/start receipt=v2 inventory={INVENTORY} entries={} upper_dev={} upper_ino={} filtered={} hidden=5 preserved=7", expected.len(), m.dev(), m.ino(), filtered);
}

// Unlike the diagnostic server, the body is owned and mutable within the child.
pub(crate) struct OwnedManifest {
    pub(crate) port: u16,
    pub(crate) unavailable_mod_probes: Arc<AtomicUsize>,
    body: Arc<Mutex<&'static str>>,
    second_body: Arc<Mutex<Option<&'static str>>>,
    first_action: Arc<Mutex<Option<Box<dyn FnOnce() + Send>>>>,
    loaded_body: Arc<Mutex<&'static str>>,
    requests: Arc<AtomicUsize>,
    served: Arc<Mutex<Vec<(String, usize)>>>,
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}
impl OwnedManifest {
    fn start() -> Self {
        Self::start_with_cold_root(None)
    }
    pub(crate) fn start_with_cold_root(cold_root: Option<PathBuf>) -> Self {
        Self::listen(cold_root, None)
    }
    pub(crate) fn start_for_supervisor(ping: Arc<AtomicBool>, mods: Arc<AtomicBool>) -> Self {
        Self::listen(None, Some((ping, mods)))
    }
    fn listen(
        cold_root: Option<PathBuf>,
        readiness: Option<(Arc<AtomicBool>, Arc<AtomicBool>)>,
    ) -> Self {
        use rustls::pki_types::PrivatePkcs8KeyDer;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let port = listener.local_addr().unwrap().port();
        let cert = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
        let config = Arc::new(
            rustls::ServerConfig::builder()
                .with_no_client_auth()
                .with_single_cert(
                    vec![cert.cert.der().clone()],
                    PrivatePkcs8KeyDer::from(cert.signing_key.serialize_der()).into(),
                )
                .unwrap(),
        );
        let body = Arc::new(Mutex::new(VALID));
        let second_body = Arc::new(Mutex::new(None));
        let requests = Arc::new(AtomicUsize::new(0));
        let served = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let (response, count, ending) = (body.clone(), requests.clone(), stop.clone());
        let observed = served.clone();
        let second_response = second_body.clone();
        let first_action = Arc::new(Mutex::new(None::<Box<dyn FnOnce() + Send>>));
        let on_first = first_action.clone();
        let loaded_body = Arc::new(Mutex::new(r#"{"Response":{}}"#));
        let loaded_response = loaded_body.clone();
        let unavailable_mod_probes = Arc::new(AtomicUsize::new(0));
        let denied = unavailable_mod_probes.clone();
        let barrier_root = readiness
            .as_ref()
            .and_then(|_| std::env::var_os("QUMA_TASK2_ROOT"))
            .map(PathBuf::from);
        let barrier = move |phase: &str| {
            if let Some(root) = &barrier_root {
                if root.join(format!("hold-{phase}")).exists() {
                    std::fs::write(root.join(format!("{phase}-held")), b"").unwrap();
                    let start = std::time::Instant::now();
                    while !root.join(format!("release-{phase}")).exists() {
                        assert!(
                            start.elapsed() < std::time::Duration::from_secs(5),
                            "{phase} barrier not released"
                        );
                        std::thread::sleep(std::time::Duration::from_millis(2));
                    }
                }
            }
        };
        let thread = std::thread::spawn(move || {
            while !ending.load(Ordering::SeqCst) {
                let (socket, _) = match listener.accept() {
                    Ok(v) => v,
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(std::time::Duration::from_millis(2));
                        continue;
                    }
                    Err(e) => panic!("HTTPS accept: {e}"),
                };
                socket
                    .set_read_timeout(Some(std::time::Duration::from_secs(5)))
                    .unwrap();
                let mut stream = rustls::StreamOwned::new(
                    rustls::ServerConnection::new(config.clone()).unwrap(),
                    socket,
                );
                let mut request = Vec::new();
                let mut buf = [0; 1024];
                while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                    let n = stream.read(&mut buf).unwrap();
                    if n == 0 {
                        break;
                    }
                    request.extend_from_slice(&buf[..n]);
                }
                if let Some((ping, mods)) = &readiness {
                    let reply = if request.starts_with(b"GET /launcher/v2/ping ") {
                        Some((ping.load(Ordering::SeqCst), r#"{"Response":"Pong!"}"#))
                    } else if request.starts_with(b"GET /launcher/v2/mods ") {
                        barrier("recovery-probe");
                        let ready = mods.load(Ordering::SeqCst);
                        if !ready {
                            denied.fetch_add(1, Ordering::SeqCst);
                        }
                        Some((ready, *loaded_response.lock().unwrap()))
                    } else if request.starts_with(b"GET /fika/headless/get ") {
                        Some((true, r#"{"headlesses":{}}"#))
                    } else {
                        None
                    };
                    if let Some((ready, body)) = reply {
                        let code = if ready { "200 OK" } else { "503 Unavailable" };
                        write!(stream, "HTTP/1.1 {code}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
                        stream.flush().unwrap();
                        continue;
                    }
                }
                if request.starts_with(b"GET /singleplayer/bundles ") {
                    let ordinal = count.fetch_add(1, Ordering::SeqCst);
                    if ordinal == 0 {
                        if let Some(action) = on_first.lock().unwrap().take() {
                            action();
                        }
                    }
                    barrier("prestart-manifest");
                    let body = if cold_root
                        .as_ref()
                        .is_some_and(|root| root.join("cold-second-invalid").exists())
                    {
                        MISSING_SIZE
                    } else if ordinal > 0 {
                        second_response
                            .lock()
                            .unwrap()
                            .unwrap_or(*response.lock().unwrap())
                    } else {
                        *response.lock().unwrap()
                    };
                    if let Some(root) = &cold_root {
                        cold::held(&QumaDirs::from_root(root.clone()), "inventory-request");
                    }
                    println!("HTTPS /singleplayer/bundles body={body}");
                    write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len()).unwrap();
                    stream.write_all(body.as_bytes()).unwrap();
                    observed.lock().unwrap().push((
                        format!("{:x}", sha2::Sha256::digest(body.as_bytes())),
                        body.len(),
                    ));
                } else {
                    stream.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").unwrap();
                }
                stream.flush().unwrap();
            }
        });
        Self {
            port,
            unavailable_mod_probes,
            body,
            second_body,
            first_action,
            loaded_body,
            requests,
            served,
            stop,
            thread: Some(thread),
        }
    }
    pub(crate) fn set_body(&self, body: &'static str) {
        *self.body.lock().unwrap() = body;
        *self.second_body.lock().unwrap() = None;
    }

    pub(crate) fn set_first_action(&self, action: impl FnOnce() + Send + 'static) {
        *self.first_action.lock().unwrap() = Some(Box::new(action));
    }

    pub(crate) fn loaded_body_handle(&self) -> Arc<Mutex<&'static str>> {
        self.loaded_body.clone()
    }

    pub(crate) fn set_second_body(&self, body: &'static str) {
        *self.second_body.lock().unwrap() = Some(body);
    }

    pub(crate) fn request_count(&self) -> usize {
        self.requests.load(Ordering::SeqCst)
    }

    pub(crate) fn stop_join(&mut self) -> std::thread::Result<()> {
        self.stop.store(true, Ordering::SeqCst);
        self.thread.take().expect("joined once").join()
    }
}
impl Drop for OwnedManifest {
    fn drop(&mut self) {
        if self.thread.is_some() {
            eprintln!("HTTPS owner was not explicitly joined");
            let _ = self.stop_join();
        }
    }
}

fn snapshot(root: &Path, dir: &Path, out: &mut BTreeMap<PathBuf, (u32, Vec<u8>)>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let p = entry.unwrap().path();
        let m = std::fs::symlink_metadata(&p).unwrap();
        out.insert(
            p.strip_prefix(root).unwrap().into(),
            (
                m.mode(),
                if m.is_file() {
                    std::fs::read(&p).unwrap()
                } else {
                    Vec::new()
                },
            ),
        );
        if m.is_dir() {
            snapshot(root, &p, out);
        }
    }
}
fn snapshot_owned_path(root: &Path, path: &Path, out: &mut BTreeMap<PathBuf, (u32, Vec<u8>)>) {
    let meta = std::fs::symlink_metadata(path).unwrap();
    assert!(
        meta.is_dir() || meta.is_file(),
        "unexpected publication source type"
    );
    out.insert(
        path.strip_prefix(root).unwrap().into(),
        (
            meta.mode(),
            if meta.is_file() {
                std::fs::read(path).unwrap()
            } else {
                Vec::new()
            },
        ),
    );
    if meta.is_dir() {
        snapshot(root, path, out);
    }
}
fn protected_snapshot(d: &QumaDirs) -> (BTreeMap<PathBuf, (u32, Vec<u8>)>, Vec<(u64, u64)>) {
    let mut out = BTreeMap::new();
    for root in [
        d.headless_upper(1),
        d.headless_overlay(1).join("wine-prefix"),
        d.root.join("headless-policy/client-1"),
        d.root.join("queue"),
        d.root.join("unrelated"),
    ] {
        snapshot(&d.root, &root, &mut out);
    }
    // Include each shared source root itself, all its descendants, and the
    // persisted configuration; the HTTPS served body is intentionally external.
    for root in [d.spt_server.clone(), d.mod_overlay(), d.runtime_upper()] {
        snapshot_owned_path(&d.root, &root, &mut out);
    }
    snapshot_owned_path(&d.root, &d.config_path(), &mut out);
    let p = d.root.join("spt-server/shared-publication.txt");
    out.insert(
        p.strip_prefix(&d.root).unwrap().into(),
        (
            std::fs::symlink_metadata(&p).unwrap().mode(),
            std::fs::read(p).unwrap(),
        ),
    );
    let ids = [
        d.headless_base.clone(),
        d.headless_upper(1),
        d.headless_work(1),
        d.headless_overlay(1),
        d.root.join("headless-policy/client-1"),
    ]
    .map(|p| {
        let m = std::fs::metadata(p).unwrap();
        (m.dev(), m.ino())
    })
    .to_vec();
    (out, ids)
}

#[test]
fn refusal_shared_source_config_snapshot_sensitivity() {
    let mut missed = Vec::new();
    for (case, source_root) in [
        ("refusal-snapshot-spt_server", Some(0)),
        ("refusal-snapshot-mod_overlay", Some(1)),
        ("refusal-snapshot-runtime_upper", Some(2)),
        ("refusal-snapshot-config_path", None),
    ] {
        // Synthetic comparator INPUT only; no product refusal or HTTP actor runs here.
        let tmp = tempfile::tempdir().unwrap();
        let dirs = QumaDirs::from_root(tmp.path().to_owned());
        for root in [
            dirs.headless_base.clone(),
            dirs.headless_upper(1),
            dirs.headless_work(1),
            dirs.headless_overlay(1).join("wine-prefix"),
            dirs.root.join("headless-policy/client-1"),
            dirs.root.join("queue"),
            dirs.root.join("unrelated"),
            dirs.spt_server.clone(),
            dirs.mod_overlay(),
            dirs.runtime_upper(),
        ] {
            std::fs::create_dir_all(root).unwrap();
        }
        std::fs::write(
            dirs.spt_server.join("shared-publication.txt"),
            b"shared sentinel\n",
        )
        .unwrap();
        std::fs::write(dirs.config_path(), b"owned baseline bytes").unwrap();
        let source = match source_root {
            Some(0) => dirs.spt_server.join("source-sensitivity.txt"),
            Some(1) => dirs.mod_overlay().join("source-sensitivity.txt"),
            Some(2) => dirs.runtime_upper().join("source-sensitivity.txt"),
            None => dirs.config_path(),
            _ => unreachable!(),
        };
        std::fs::write(&source, b"owned baseline bytes").unwrap();
        let before = protected_snapshot(&dirs);
        std::fs::write(&source, b"owned injected bytes").unwrap();
        let after = protected_snapshot(&dirs);
        let detected = before != after;
        std::fs::write(&source, b"owned baseline bytes").unwrap();
        let restored = protected_snapshot(&dirs) == before;
        println!("ORACLE case={case} synthetic=true baseline_entries={} injected_detected={detected} restored={restored}", before.0.len());
        let removed = tmp.close();
        assert!(removed.is_ok(), "{case} fixture removal: {removed:?}");
        if !detected || !restored {
            missed.push(case);
        }
    }
    assert!(
        missed.is_empty(),
        "shared/config preservation oracle misses {missed:?}"
    );
}
fn trace(d: &QumaDirs) -> Vec<String> {
    std::fs::read_to_string(d.root.join("docker-requests.log"))
        .unwrap_or_default()
        .lines()
        .map(str::to_owned)
        .collect()
}
/// New preparation-only/refusal cases must not inherit the old one-Start oracle.
/// Positive lifecycle cases declare their own exact counts too.
pub(crate) fn assert_owned_trace(case: &str, lines: &[String]) {
    let (starts, stops, inspects) = match case {
        "diagnostic-publication-owned-placement" | "diagnostic-publication-owned-v2-equal" => {
            (0, 0, 2)
        }
        "diagnostic-publication-owned-pending-conflict"
        | "diagnostic-publication-owned-overlap-record" => {
            let inspects = if case == "diagnostic-publication-owned-pending-conflict" {
                4
            } else {
                3
            };
            assert_eq!(
                lines.iter().map(String::as_str).collect::<Vec<_>>(),
                vec!["GET /containers/fika-headless-1/json HTTP/1.1"; inspects],
                "{case} exact baseline/interruption/refusal trace: {lines:?}"
            );
            (0, 0, inspects)
        }
        "diagnostic-publication-owned-native-hardlink-activation" => {
            assert_eq!(
                lines.iter().map(String::as_str).collect::<Vec<_>>(),
                vec!["GET /containers/fika-headless-1/json HTTP/1.1"; 3],
                "{case} exact empty-v3 preparation/native-prerequisite refusal trace: {lines:?}"
            );
            (0, 0, 3)
        }
        "diagnostic-publication-owned-native-restoration-namespace" => {
            assert_eq!(
                lines.iter().map(String::as_str).collect::<Vec<_>>(),
                vec!["GET /containers/fika-headless-1/json HTTP/1.1"; 5],
                "{case} exact v4 preparation/native hide/restoration namespace refusal trace: {lines:?}"
            );
            (0, 0, 5)
        }
        "diagnostic-publication-owned-native-batch-bound" => {
            assert_eq!(
                lines.iter().map(String::as_str).collect::<Vec<_>>(),
                vec!["GET /containers/fika-headless-1/json HTTP/1.1"; 14],
                "{case} exact preparation/six native reconciliation trace: {lines:?}"
            );
            (0, 0, 14)
        }
        "diagnostic-publication-owned-update" | "diagnostic-publication-owned-obsolete-genuine" => {
            (0, 0, 4)
        }
        "diagnostic-publication-owned-update-start" => (1, 0, 4),
        "diagnostic-publication-owned-receipt-retry" => {
            let mut expected = vec!["GET /containers/fika-headless-1/json HTTP/1.1"; 5];
            expected.push("POST /containers/fika-headless-1/start HTTP/1.1");
            assert_eq!(
                lines.iter().map(String::as_str).collect::<Vec<_>>(),
                expected,
                "{case} baseline/fault/retry request order: {lines:?}"
            );
            (1, 0, 5)
        }
        "diagnostic-publication-owned-unrelated-start" => (1, 0, 2),
        "diagnostic-publication-owned-seed-cache" => (0, 0, 6),
        "diagnostic-publication-owned-cancelled-inventory"
        | "diagnostic-publication-owned-cancelled-commit" => (0, 0, 1),
        "diagnostic-publication-owned-detached-caller-control" => (1, 0, 2),
        "diagnostic-publication-owned-publisher-remove-lease" => (0, 0, 1),
        "diagnostic-publication-owned-publisher-private-running" => (1, 0, 4),
        "diagnostic-publication-owned-source-mutation"
        | "diagnostic-publication-owned-source-confinement" => (0, 0, 3),
        "diagnostic-publication-owned-v2-obsolete"
        | "diagnostic-publication-owned-v2-obsolete-hardlink"
        | "diagnostic-publication-owned-v2-obsolete-orphan-token"
        | "diagnostic-publication-owned-v2-changed"
        | "diagnostic-publication-owned-modified-copy"
        | "diagnostic-publication-owned-missing-token"
        | "diagnostic-publication-owned-changed-token"
        | "diagnostic-publication-owned-missing-record"
        | "diagnostic-publication-owned-missing-entry"
        | "diagnostic-publication-owned-missing-generation"
        | "diagnostic-publication-owned-changed-generation"
        | "diagnostic-publication-owned-replaced-upper" => (0, 0, 3),
        _ => panic!("undeclared owned-materialization child: {case}"),
    };
    assert_eq!(
        lines.iter().filter(|s| s.contains("/start")).count(),
        starts,
        "{case} start count: {lines:?}"
    );
    assert_eq!(
        lines.iter().filter(|s| s.contains("/stop")).count(),
        stops,
        "{case} stop count: {lines:?}"
    );
    assert_eq!(
        lines
            .iter()
            .filter(|s| s.as_str() == "GET /containers/fika-headless-1/json HTTP/1.1")
            .count(),
        inspects,
        "{case} inspect count: {lines:?}"
    );
    assert_eq!(
        lines.len(),
        starts + stops + inspects,
        "{case} unexpected lifecycle requests: {lines:?}"
    );
    assert!(
        lines
            .iter()
            .all(|s| s == "GET /containers/fika-headless-1/json HTTP/1.1"
                || (starts == 1 && s == "POST /containers/fika-headless-1/start HTTP/1.1")),
        "{case} unexpected Docker call: {lines:?}"
    );
}

pub(crate) fn assert_owned_request_time(dirs: &QumaDirs, case: &str) {
    if case == "diagnostic-publication-owned-publisher-private-running" {
        const REL: &str = "BepInEx/plugins/PublicationLifecycle.dll";
        assert!(
            crate::server_transition::TransitionGuard::try_acquire(dirs).is_err(),
            "ordinary private-copy Start released real T"
        );
        assert!(
            PolicyOperationGuard::acquire(dirs, 1).is_err(),
            "ordinary private-copy Start released real P"
        );
        assert_eq!(
            std::fs::read(dirs.headless_upper(1).join(REL)).unwrap(),
            b"revision-one"
        );
        let receipt: serde_json::Value = serde_json::from_slice(
            &std::fs::read(dirs.root.join("headless-policy/client-1/preparation.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(receipt["version"], 2);
        assert!(
            receipt["files"][REL].is_object(),
            "ordinary Start preceded private-copy verification"
        );
        return;
    }
    if case == "diagnostic-publication-owned-detached-caller-control" {
        assert!(
            crate::server_transition::TransitionGuard::try_acquire(dirs).is_err(),
            "negative control did not retain actual T through Start"
        );
        assert!(
            PolicyOperationGuard::acquire(dirs, 1).is_err(),
            "negative control did not retain actual P through Start"
        );
        return;
    }
    // Unexpected Starts in refusal cases must reach the real lifecycle caller's
    // assertion, not turn RED into a fixture-oracle/thread failure.
    if !matches!(
        case,
        "diagnostic-publication-owned-update-start"
            | "diagnostic-publication-owned-unrelated-start"
    ) {
        return;
    }
    assert!(
        crate::server_transition::TransitionGuard::try_acquire(dirs).is_err(),
        "Start released source authority"
    );
    assert!(
        PolicyOperationGuard::acquire(dirs, 1).is_err(),
        "Start released client authority"
    );
    if case == "diagnostic-publication-owned-update-start" {
        const REL: &str = "BepInEx/plugins/PublicationLifecycle.dll";
        assert_eq!(
            std::fs::read(dirs.headless_upper(1).join(REL)).unwrap(),
            b"revision-two"
        );
        let receipt: serde_json::Value = serde_json::from_slice(
            &std::fs::read(dirs.root.join("headless-policy/client-1/preparation.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(receipt["version"], 2);
        assert!(
            receipt["files"][REL].is_object(),
            "Start preceded current verification"
        );
    }
}

pub(crate) fn assert_trace(case: &str, lines: &[String]) {
    let starts = lines.iter().filter(|s| s.contains("/start")).count();
    let stops = lines.iter().filter(|s| s.contains("/stop")).count();
    assert_eq!(
        starts,
        if case == "diagnostic-publication-nested-owned" {
            2
        } else {
            1
        },
        "start count {lines:?}"
    );
    assert_eq!(
        stops,
        if case == "diagnostic-publication-nested-owned" {
            2
        } else {
            usize::from(case.ends_with("missing-size") || case == "diagnostic-publication-nested")
        },
        "stop count {lines:?}"
    );
    assert!(
        lines
            .iter()
            .all(|s| s == "GET /containers/fika-headless-1/json HTTP/1.1"
                || s == "POST /containers/fika-headless-1/start HTTP/1.1"
                || s == "POST /containers/fika-headless-1/stop?t=1 HTTP/1.1"),
        "unexpected Docker call {lines:?}"
    );
}

pub(crate) async fn run_nested_publication_case(f: Fixture, owned: bool) {
    let mut server = OwnedManifest::start();
    let result = std::panic::AssertUnwindSafe(async {
        *server.body.lock().unwrap() = NESTED_MANIFEST;
        let mut config = crate::config::Config::default();
        config.server_host = Some("127.0.0.1".into());
        config.server_port = Some(server.port);
        config.save(&f.dirs.config_path()).unwrap();
        for root in [f.dirs.runtime_upper(), f.dirs.root.join("queue")] {
            std::fs::create_dir_all(root).unwrap();
        }
        for (name, bytes) in PRESERVED {
            let path = preserved_path(&f.dirs, name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, bytes).unwrap();
        }
        let spt = crate::spt::server::SptClient::new("127.0.0.1", server.port).unwrap();
        let source = f.dirs.mod_overlay().join(NESTED_SOURCE);
        std::fs::create_dir_all(source.parent().unwrap()).unwrap();
        std::fs::write(source, b"bundle").unwrap();
        if owned {
            let plugin = f.dirs.mod_overlay().join(NESTED_PLUGIN);
            std::fs::create_dir_all(plugin.parent().unwrap()).unwrap();
            std::fs::write(plugin, b"first-plugin").unwrap();
        }
        let marker = f.dirs.spt_server.join("SPT_Runtime/SPT.Server.deps.json");
        std::fs::create_dir_all(marker.parent().unwrap()).unwrap();
        std::fs::write(marker, b"{}").unwrap();
        let guard = super::preparation_guard(&f.dirs, 1).unwrap();
        lifecycle::start_locked(&f.manager, &f.dirs, &spt, &f.db, 1, guard)
            .await
            .unwrap();
        assert_eq!(server.requests.load(Ordering::SeqCst), 1);
        let bundle_identity = std::fs::metadata(f.dirs.headless_upper(1).join(NESTED_DESTINATION)).unwrap();
        let guard = super::preparation_guard(&f.dirs, 1).unwrap();
        guard.validate(&f.dirs, 1).unwrap();
        f.manager.stop("fika-headless-1").await.unwrap();
        drop(guard);
        if owned {
            let old_plugin = std::fs::metadata(f.dirs.headless_upper(1).join(NESTED_PLUGIN)).unwrap();
            std::fs::write(f.dirs.mod_overlay().join(NESTED_PLUGIN), b"second-plugin").unwrap();
            let guard = super::preparation_guard(&f.dirs, 1).unwrap();
            lifecycle::start_locked(&f.manager, &f.dirs, &spt, &f.db, 1, guard).await.unwrap();
            assert_eq!(server.requests.load(Ordering::SeqCst), 2);
            let current = std::fs::metadata(f.dirs.headless_upper(1).join(NESTED_PLUGIN)).unwrap();
            assert_ne!((old_plugin.dev(), old_plugin.ino()), (current.dev(), current.ino()));
            let bundle = std::fs::metadata(f.dirs.headless_upper(1).join(NESTED_DESTINATION)).unwrap();
            assert_eq!((bundle.dev(), bundle.ino()), (bundle_identity.dev(), bundle_identity.ino()));
            let guard = super::preparation_guard(&f.dirs, 1).unwrap();
            f.manager.stop("fika-headless-1").await.unwrap();
            drop(guard);
            std::fs::write(f.dirs.mod_overlay().join(NESTED_PLUGIN), b"third-plugin").unwrap();
        }
        let plugin_identity = || {
            let file = std::fs::File::open(f.dirs.headless_upper(1).join(NESTED_PLUGIN)).unwrap();
            let metadata = file.metadata().unwrap();
            (metadata.dev(), metadata.ino(), metadata.nlink(), materialization_token(&file))
        };
        let private_identity = if owned { Some(plugin_identity()) } else { None };
        for body in [
            r#"[{"ModPath":"user/mods/Example","FileName":"assets/example.bundle","Crc":2776314621,"Size":6},{"ModPath":"user/mods/../bad","FileName":"late.bundle","Crc":2776314621,"Size":6}]"#,
            r#"[{"ModPath":"user/mods/Example","FileName":"assets/example.bundle","Crc":2776314621,"Size":6},{"ModPath":"user/mods/Example","FileName":"late/../bad.bundle","Crc":2776314621,"Size":6}]"#,
        ] {
            *server.body.lock().unwrap() = body;
            let before = protected_snapshot(&f.dirs);
            let prior_trace = trace(&f.dirs);
            let prior_requests = server.requests.load(Ordering::SeqCst);
            let receipt_path = f.dirs.root.join("headless-policy/client-1/preparation.json");
            let prior_receipt = std::fs::read(&receipt_path).unwrap();
            let guard = super::preparation_guard(&f.dirs, 1).unwrap();
            let error = lifecycle::start_locked(&f.manager, &f.dirs, &spt, &f.db, 1, guard)
                .await.expect_err("late invalid manifest must not start");
            assert!(format!("{error:#}").contains("unsafe or inconsistent SPT bundle path"), "{error:#}");
            assert_eq!(server.requests.load(Ordering::SeqCst), prior_requests + 1);
            assert_eq!(std::fs::read(receipt_path).unwrap(), prior_receipt);
            assert_eq!(protected_snapshot(&f.dirs), before);
            if let Some(expected) = &private_identity {
                assert_eq!(&plugin_identity(), expected);
            }
            let bundle = std::fs::metadata(f.dirs.headless_upper(1).join(NESTED_DESTINATION)).unwrap();
            assert_eq!((bundle.dev(), bundle.ino()), (bundle_identity.dev(), bundle_identity.ino()));
            let after_trace = trace(&f.dirs);
            assert!(after_trace[prior_trace.len()..].iter().all(|line| line == "GET /containers/fika-headless-1/json HTTP/1.1"));
        }
        assert_eq!(
            trace(&f.dirs)
                .iter()
                .filter(|line| line.contains("/start"))
                .count(),
            if owned { 2 } else { 1 }
        );
    })
    .catch_unwind()
    .await;
    let join = server.stop_join();
    assert!(join.is_ok());
    assert!(std::net::TcpStream::connect(("127.0.0.1", server.port)).is_err());
    if let Err(panic) = result {
        std::panic::resume_unwind(panic);
    }
}

pub(crate) async fn run_publication_case(f: Fixture, negative: bool) {
    let mut server = OwnedManifest::start();
    let result = std::panic::AssertUnwindSafe(async {
        let mut config = crate::config::Config::default();
        config.server_host = Some("127.0.0.1".into());
        config.server_port = Some(server.port);
        config.save(&f.dirs.config_path()).unwrap();
        let spt = crate::spt::server::SptClient::new("127.0.0.1", server.port).unwrap();
        seed(&f.dirs);
        let p = f.dirs.root.join("queue/queued.txt");
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, b"queued sentinel\n").unwrap();
        assert!(!f.dirs.root.join("headless-policy/client-1/preparation.json").exists());
        assert!(!f.dirs.headless_upper(1).join(OUTPUT[0].0).exists());
        let policy = PolicySnapshot::load(&f.db.lock()).unwrap();
        let guard = crate::headless::exclusions::test_support::preparation_guard(&f.dirs, 1).unwrap();
        super::super::reconcile_private_overlay(&f.dirs, &policy, 1, &guard).unwrap();
        drop(guard);
        let guard = crate::headless::exclusions::test_support::preparation_guard(&f.dirs, 1).unwrap();
        lifecycle::start_locked(&f.manager, &f.dirs, &spt, &f.db, 1, guard).await.unwrap();
        assert_eq!(server.requests.load(Ordering::SeqCst),1);
        assert_request_time(&f.dirs);
        let baseline_trace = trace(&f.dirs);
        assert_eq!(baseline_trace.iter().filter(|s| s.contains("/start")).count(), 1);
        if negative {
            let guard = crate::headless::exclusions::test_support::preparation_guard(&f.dirs, 1).unwrap();
            guard.validate(&f.dirs,1).unwrap();
            f.manager.stop("fika-headless-1").await.unwrap();
            drop(guard);
            *server.body.lock().unwrap() = MISSING_SIZE;
            let before = protected_snapshot(&f.dirs);
            let prior_receipt = std::fs::read(f.dirs.root.join("headless-policy/client-1/preparation.json")).unwrap();
            let prior_trace = trace(&f.dirs);
            let prior_requests = server.requests.load(Ordering::SeqCst);
            assert_eq!(prior_requests, 1);
            assert_eq!(prior_trace.iter().filter(|s| s.contains("/stop")).count(),1);
            let guard = crate::headless::exclusions::test_support::preparation_guard(&f.dirs,1).unwrap();
            let error = lifecycle::start_locked(&f.manager, &f.dirs, &spt, &f.db, 1, guard).await.expect_err("missing Size started");
            assert!(format!("{error:#}").contains("invalid SPT bundle manifest"), "wrong error: {error:#}");
            assert_eq!(server.requests.load(Ordering::SeqCst), prior_requests + 1, "malformed request not observed");
            let after_trace = trace(&f.dirs);
            assert!(after_trace[prior_trace.len()..].iter().all(|s| s == "GET /containers/fika-headless-1/json HTTP/1.1"), "refusal lifecycle delta: {after_trace:?}");
            assert_eq!(std::fs::read(f.dirs.root.join("headless-policy/client-1/preparation.json")).unwrap(), prior_receipt);
            assert_eq!(protected_snapshot(&f.dirs), before, "refusal changed durable state");
            println!("missing Size refusal={error:#}; manifest_requests={} prior_receipt_bytes={} protected_paths={} root_ids={:?} refusal_docker_delta={:?}",server.requests.load(Ordering::SeqCst),prior_receipt.len(),before.0.len(),before.1,&after_trace[prior_trace.len()..]);
        }
        println!("publication baseline trace={:?} HTTPS requests={} no create/remove/drain", trace(&f.dirs), server.requests.load(Ordering::SeqCst));
    }).catch_unwind().await;
    let join = server.stop_join();
    let closed = std::net::TcpStream::connect(("127.0.0.1", server.port)).is_err();
    println!("HTTPS owner joined={} closed={closed}", join.is_ok());
    assert!(join.is_ok() && closed, "HTTPS owner cleanup failed");
    if let Err(panic) = result {
        std::panic::resume_unwind(panic);
    }
}
use futures_util::FutureExt;
