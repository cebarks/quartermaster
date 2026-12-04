//! Isolated child environment: this is an inspection double, not real Podman.
use std::{
    io::{Read, Write},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
};
pub fn inspected(test: &str, run: impl FnOnce()) {
    if std::env::var_os("QUMA_OPERATOR_REAL_CONTAINER").is_some() {
        eprintln!("ACTUAL DISPOSABLE PODMAN CONTAINER (externally verified by smoke driver)");
        run();
        return;
    }
    if std::env::var_os("QUMA_OPERATOR_INSPECTION_CHILD").is_some() {
        run();
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let socket = root.path().join("podman.sock");
    let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
    let done = Arc::new(AtomicBool::new(false));
    let stop = done.clone();
    let lifecycle = test.contains("lifecycle");
    let log = root.path().join("requests.log");
    let request_log = log.clone();
    let server = std::thread::spawn(move || {
        while let Ok((mut stream, _)) = listener.accept() {
            if stop.load(Ordering::SeqCst) {
                break;
            }
            stream
                .set_read_timeout(Some(std::time::Duration::from_secs(5)))
                .unwrap();
            let mut buf = [0; 8192];
            let n = stream.read(&mut buf).unwrap();
            let request = String::from_utf8_lossy(&buf[..n]);
            let line = request.lines().next().unwrap();
            writeln!(
                std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(&request_log)
                    .unwrap(),
                "{line}"
            )
            .unwrap();
            let mutation = lifecycle
                && (request.contains("/stop?")
                    || request.contains("/stop ")
                    || request.contains("/start "));
            assert!(
                request.contains("/json ") || mutation,
                "unexpected request: {request}"
            );
            let (status, body) = if mutation {
                ("204 No Content", "")
            } else if request.contains("failed") {
                (
                    "500 Internal Server Error",
                    r#"{"message":"inspection failed"}"#,
                )
            } else if request.contains("unknown") {
                ("200 OK", r#"{"State":{}}"#)
            } else if request.contains("running") {
                ("200 OK", r#"{"State":{"Status":"running","Running":true}}"#)
            } else {
                ("200 OK", r#"{"State":{"Status":"exited","Running":false}}"#)
            };
            write!(stream, "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
        }
    });
    eprintln!("PRIVATE INSPECTION DOUBLE, not actual Podman");
    let status = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", test, "--nocapture"])
        .env("QUMA_OPERATOR_INSPECTION_CHILD", "1")
        .env("QUMA_OPERATOR_REQUEST_LOG", log)
        .env("DOCKER_HOST", format!("unix://{}", socket.display()))
        .status()
        .unwrap();
    done.store(true, Ordering::SeqCst);
    let _ = std::os::unix::net::UnixStream::connect(socket);
    server.join().unwrap();
    assert!(status.success());
}
