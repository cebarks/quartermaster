#![allow(clippy::unwrap_used)]
use crate::{container::ContainerManager, db::Database, dirs::QumaDirs};
pub(crate) mod creation_intent;
mod publication;
pub(crate) use publication::cold::run_matrix as run_cold_creation_matrix;
pub(crate) use publication::manifest::b1_revalidation_barrier;
pub(crate) use publication::seed as seed_publication;
pub(crate) use publication::OwnedManifest;
pub(crate) use publication::{
    run_filtered_matrix, run_manifest_matrix, run_namespace_matrix, run_nested_publication_case,
    run_ownership_matrix, run_publication_case,
};
use std::{
    collections::BTreeMap,
    io::{Read, Write},
    os::unix::net::UnixListener,
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
};

pub(crate) fn preparation_temporary(upper: &std::path::Path) -> Option<PathBuf> {
    preparation_temporary_with_size(upper, None)
}

pub(crate) fn preparation_temporary_with_size(
    upper: &std::path::Path,
    expected_size: Option<u64>,
) -> Option<PathBuf> {
    let mut matches = std::fs::read_dir(upper)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| {
            path.file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with(".quma-preparation-")
        })
        .filter(|path| {
            let metadata = std::fs::symlink_metadata(path).unwrap();
            // Completed stages await batch publication alongside the paused copy.
            metadata.is_file() && expected_size.is_none_or(|size| metadata.len() == size)
        });
    let temporary = matches.next();
    assert!(
        matches.next().is_none(),
        "multiple matching preparation temporaries"
    );
    temporary
}

/// Real HTTPS manifest endpoint for the production CLI's configured SPT client.
pub(crate) struct ManifestServer {
    pub port: u16,
    pub requests: Arc<std::sync::atomic::AtomicUsize>,
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl ManifestServer {
    fn stop_and_join(&mut self) -> std::thread::Result<()> {
        self.stop.store(true, Ordering::SeqCst);
        self.thread.take().expect("manifest already joined").join()
    }

    pub(crate) fn start() -> Self {
        Self::listen(false)
    }

    fn start_publication() -> Self {
        Self::listen(true)
    }

    fn listen(publication: bool) -> Self {
        use rustls::pki_types::PrivatePkcs8KeyDer;
        use std::net::TcpListener;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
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
        let stop = Arc::new(AtomicBool::new(false));
        let requests = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (ending, count) = (stop.clone(), requests.clone());
        let thread = std::thread::spawn(move || {
            while !ending.load(Ordering::SeqCst) {
                let (socket, _) = match listener.accept() {
                    Ok(value) => value,
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(std::time::Duration::from_millis(2));
                        continue;
                    }
                    Err(e) => panic!("manifest listener: {e}"),
                };
                socket
                    .set_read_timeout(Some(std::time::Duration::from_secs(5)))
                    .unwrap();
                let connection = rustls::ServerConnection::new(config.clone()).unwrap();
                let mut stream = rustls::StreamOwned::new(connection, socket);
                let mut request = Vec::new();
                let mut buf = [0; 1024];
                while !request.windows(4).any(|part| part == b"\r\n\r\n") {
                    let n = stream.read(&mut buf).unwrap();
                    if n == 0 {
                        break;
                    }
                    request.extend_from_slice(&buf[..n]);
                }
                if request.starts_with(b"GET /singleplayer/bundles ") {
                    count.fetch_add(1, Ordering::SeqCst);
                    let body = b"[{\"ModPath\":\"user/mods/Example\",\"FileName\":\"example.bundle\",\"Crc\":2776314621,\"Size\":6}]";
                    write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len()).unwrap();
                    stream.write_all(body).unwrap();
                } else if publication && request.starts_with(b"GET /launcher/v2/mods ") {
                    let body = br#"{"Response":{"ExampleGuid":{"ModGuid":"ExampleGuid"}}}"#;
                    write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len()).unwrap();
                    stream.write_all(body).unwrap();
                } else {
                    stream.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").unwrap();
                }
                stream.flush().unwrap();
            }
        });
        Self {
            port,
            requests,
            stop,
            thread: Some(thread),
        }
    }
}

impl Drop for ManifestServer {
    fn drop(&mut self) {
        if self.thread.is_some() {
            let _ = self.stop_and_join();
        }
    }
}

struct ChildObservation {
    output: Option<std::process::Output>,
    errors: Vec<String>,
    signal_attempted: bool,
    signal_on_error_probe: bool,
    reaped: bool,
    late_notification: bool,
    unresolved_child: Option<UnresolvedChild>,
    reap_probe_errors: usize,
    cleanup_deadline_expired: bool,
}

// Independent synchronous cleanup authority for the synthetic persistent-probe
// control. Acquire before injection under exclusive, unreaped Child ownership.
// Never fall back to signaling a numeric PID.
struct ContainedChild {
    pidfd: std::os::fd::OwnedFd,
    child_id: u32,
    input: Option<std::process::ChildStdin>,
    reaped: bool,
}

impl ContainedChild {
    fn acquire(child: &mut std::process::Child, fail_setup: bool) -> std::io::Result<Self> {
        use std::os::fd::FromRawFd;
        let setup = (|| {
            let mut action: libc::sigaction = unsafe { std::mem::zeroed() };
            if unsafe { libc::sigaction(libc::SIGCHLD, std::ptr::null(), &mut action) } != 0 {
                return Err(std::io::Error::last_os_error());
            }
            if action.sa_sigaction != libc::SIG_DFL || action.sa_flags & libc::SA_NOCLDWAIT != 0 {
                return Err(std::io::Error::other(
                    "SIGCHLD does not preserve exclusive child ownership",
                ));
            }
            if fail_setup {
                return Err(std::io::Error::other(
                    "controlled pidfd acquisition failure",
                ));
            }
            if child.try_wait()?.is_some() {
                return Err(std::io::Error::other(
                    "controlled child exited before pidfd acquisition",
                ));
            }
            // No competing wait/reaper. An exit here retains the direct child's
            // PID as a zombie, so pidfd_open cannot bind a recycled PID.
            let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, child.id(), 0) };
            if fd < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(Self {
                pidfd: unsafe { std::os::fd::OwnedFd::from_raw_fd(fd as i32) },
                child_id: child.id(),
                input: child.stdin.take(),
                reaped: false,
            })
        })();
        if setup.is_err() {
            // Cooperative EOF only on setup failure; injection never starts.
            drop(child.stdin.take());
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            loop {
                match child.try_wait() {
                    Ok(Some(_)) => break,
                    Ok(None) if std::time::Instant::now() < deadline => {
                        std::thread::park_timeout(std::time::Duration::from_millis(2));
                    }
                    state => return Err(std::io::Error::other(format!("containment setup failed; cooperative cleanup unresolved: {state:?}; setup={:?}", setup.err()))),
                }
            }
        }
        setup
    }

    fn live(&self) -> std::io::Result<bool> {
        use std::os::fd::AsRawFd;
        let mut event = libc::pollfd {
            fd: self.pidfd.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        match unsafe { libc::poll(&mut event, 1, 0) } {
            0 => Ok(true),
            1 if event.revents & libc::POLLIN != 0 => Ok(false),
            _ => Err(std::io::Error::other(format!(
                "pidfd liveness poll: {} revents={}",
                std::io::Error::last_os_error(),
                event.revents
            ))),
        }
    }

    fn reap(&mut self) -> std::io::Result<()> {
        use std::os::fd::AsRawFd;
        if self.reaped {
            return Ok(());
        }
        let fd = self.pidfd.as_raw_fd();
        if unsafe {
            libc::syscall(
                libc::SYS_pidfd_send_signal,
                fd,
                libc::SIGKILL,
                std::ptr::null::<libc::siginfo_t>(),
                0,
            )
        } < 0
        {
            return Err(std::io::Error::last_os_error());
        }
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        loop {
            let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
            if unsafe {
                libc::waitid(
                    libc::P_PIDFD,
                    fd as libc::id_t,
                    &mut info,
                    libc::WEXITED | libc::WNOHANG,
                )
            } != 0
            {
                return Err(std::io::Error::last_os_error());
            }
            if unsafe { info.si_pid() } != 0 {
                self.reaped = true;
                drop(self.input.take());
                let pid = unsafe { info.si_pid() };
                let status = unsafe { info.si_status() };
                println!("independent waitid P_PIDFD: bound_child={} reaped_child={pid} code={} status={status}", self.child_id, info.si_code);
                if pid as u32 != self.child_id {
                    return Err(std::io::Error::other("pidfd reap identity mismatch"));
                }
                return Ok(());
            }
            if std::time::Instant::now() >= deadline {
                return Err(std::io::Error::other(
                    "independent pidfd reap deadline expired",
                ));
            }
            std::thread::park_timeout(std::time::Duration::from_millis(2));
        }
    }
}

impl Drop for ContainedChild {
    fn drop(&mut self) {
        if !self.reaped {
            if let Err(error) = self.reap() {
                eprintln!("BLOCKER: independent child containment cleanup failed: {error}");
            }
        }
    }
}

#[test]
fn owned_child_containment_setup_failure_closes_and_reaps() {
    let mut child = std::process::Command::new("cat")
        .stdin(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let error = ContainedChild::acquire(&mut child, true).err().unwrap();
    let reaped = child.try_wait().unwrap().is_some();
    println!("containment setup error={error}; cooperative_eof=true reaped={reaped} raw_signals=0 fault_injection_started=false");
    assert!(reaped);
    assert_eq!(error.to_string(), "controlled pidfd acquisition failure");
}

// A persistently failed OS wait cannot authenticate a numeric signal or be
// reported as reaped. Static retention is only a blocker, NOT OS containment.
// The controlled persistent-error fixture has a separately acquired pidfd owner
// and retires this handle after independent reap, before it unwinds.
struct UnresolvedChild(Option<std::process::Child>);

impl Drop for UnresolvedChild {
    fn drop(&mut self) {
        static RETAINED: std::sync::OnceLock<std::sync::Mutex<Vec<std::process::Child>>> =
            std::sync::OnceLock::new();
        if let Some(child) = self.0.take() {
            RETAINED
                .get_or_init(Default::default)
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(child);
        }
    }
}

enum EscalationDecision {
    Reaped(std::process::ExitStatus),
    Signaled(std::io::Result<()>),
    Unresolved(std::io::Error),
}

// This is the actual signaling decision. The test intercepts its callback;
// it never exercises a potentially reused numeric PID.
fn escalation_decision(
    probe: std::io::Result<Option<std::process::ExitStatus>>,
    signal: impl FnOnce() -> std::io::Result<()>,
) -> EscalationDecision {
    match probe {
        Ok(Some(status)) => EscalationDecision::Reaped(status),
        Ok(None) => EscalationDecision::Signaled(signal()),
        Err(e) => EscalationDecision::Unresolved(e),
    }
}

#[test]
fn owned_child_escalation_error_never_signals() {
    let mut sentinel = std::process::Command::new("sleep")
        .arg("30")
        .spawn()
        .unwrap();
    let mut attempted = 0;
    let decisions: Vec<_> = [libc::ECHILD, libc::EINTR]
        .into_iter()
        .map(|code| {
            escalation_decision(Err(std::io::Error::from_raw_os_error(code)), || {
                attempted += 1;
                Ok(()) // Intercepts every possible signal at this boundary.
            })
        })
        .collect();
    let sentinel_alive = match sentinel.try_wait() {
        Ok(state) => state.is_none(),
        Err(e) => {
            let _retained = UnresolvedChild(Some(sentinel));
            panic!("sentinel ownership unresolved before safe teardown: {e}");
        }
    };
    let stop = if sentinel_alive {
        sentinel.kill()
    } else {
        Ok(())
    };
    let reap = sentinel.wait();
    assert!(
        stop.is_ok() && reap.is_ok(),
        "owned sentinel cleanup: {stop:?} {reap:?}"
    );
    println!("synthetic escalation Err decisions={} intercepted_signals={attempted} sentinel_alive={sentinel_alive}", decisions.len());
    assert_eq!(
        attempted, 0,
        "unverified Err authorized an intercepted signal"
    );
    assert!(decisions
        .into_iter()
        .all(|decision| matches!(decision, EscalationDecision::Unresolved(_))));
}

fn nonblocking<T: std::os::fd::AsRawFd>(pipe: &T) -> std::io::Result<()> {
    let fd = pipe.as_raw_fd();
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

fn drain_pipe<R: Read>(pipe: &mut Option<R>, bytes: &mut Vec<u8>, errors: &mut Vec<String>) {
    if let Some(reader) = pipe.as_mut() {
        let mut buf = [0; 8192];
        match reader.read(&mut buf) {
            Ok(0) => *pipe = None,
            Ok(n) => bytes.extend_from_slice(&buf[..n]),
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::Interrupted
                ) =>
            {
                ()
            }
            Err(e) => {
                errors.push(format!("child output read: {e}"));
                *pipe = None;
            }
        }
    }
}

/// The sole owner retains Child until try_wait/kill/wait completes. No other
/// thread can reap it, and no saved numeric PID is ever signaled.
fn wait_owned_child(
    child: std::process::Child,
    timeout: std::time::Duration,
    after_reap: impl FnOnce() -> bool,
    inject_output_error: bool,
    inject_wait_error: bool,
) -> ChildObservation {
    wait_owned_child_controlled(
        child,
        timeout,
        after_reap,
        inject_output_error,
        inject_wait_error,
        false,
        false,
    )
}

fn wait_owned_child_controlled(
    mut child: std::process::Child,
    timeout: std::time::Duration,
    after_reap: impl FnOnce() -> bool,
    inject_output_error: bool,
    inject_wait_error: bool,
    persistent_error: bool,
    intercept_signals: bool,
) -> ChildObservation {
    let mut errors = Vec::new();
    let mut stdout = child.stdout.take();
    let mut stderr = child.stderr.take();
    if stdout.as_ref().is_some_and(|p| nonblocking(p).is_err()) {
        errors.push("could not make child stdout nonblocking".into());
        stdout = None;
    }
    if stderr.as_ref().is_some_and(|p| nonblocking(p).is_err()) {
        errors.push("could not make child stderr nonblocking".into());
        stderr = None;
    }
    let (mut out, mut err) = (Vec::new(), Vec::new());
    if inject_output_error {
        struct BrokenReader;
        impl Read for BrokenReader {
            fn read(&mut self, _buf: &mut [u8]) -> std::io::Result<usize> {
                Err(std::io::Error::other("controlled output read failure"))
            }
        }
        let mut broken = Some(BrokenReader);
        drain_pipe(&mut broken, &mut out, &mut errors);
    }
    let deadline = std::time::Instant::now() + timeout;
    let mut status = None;
    let mut signal_attempted = false;
    let mut signal_on_error_probe = false;
    let mut reap_probe_errors = 0;
    let mut cleanup_deadline_expired = false;
    while status.is_none() {
        drain_pipe(&mut stdout, &mut out, &mut errors);
        drain_pipe(&mut stderr, &mut err, &mut errors);
        if inject_wait_error {
            break;
        }
        match child.try_wait() {
            Ok(Some(value)) => status = Some(value),
            Ok(None) => (),
            Err(e) => {
                errors.push(format!("child try_wait: {e}"));
                break;
            }
        }
        if status.is_some() {
            break;
        }
        if std::time::Instant::now() >= deadline {
            break;
        }
        std::thread::park_timeout(
            deadline
                .saturating_duration_since(std::time::Instant::now())
                .min(std::time::Duration::from_millis(2)),
        );
    }
    if status.is_none() {
        // Recheck under the same Child owner before signaling. Even if it exits
        // immediately after this check, its unreaped PID cannot be reused.
        // The controlled error is delivered to the actual escalation decision,
        // not converted to a string before a later successful probe.
        let probe = if inject_wait_error {
            Err(std::io::Error::from_raw_os_error(libc::ECHILD))
        } else {
            child.try_wait()
        };
        let probe_was_error = probe.is_err();
        match escalation_decision(probe, || {
            if intercept_signals {
                Ok(())
            } else {
                child.kill()
            }
        }) {
            EscalationDecision::Reaped(value) => status = Some(value),
            EscalationDecision::Signaled(result) => {
                signal_on_error_probe |= probe_was_error;
                signal_attempted = true;
                if let Err(e) = result {
                    errors.push(format!("owned child kill (possibly already exited): {e}"));
                }
            }
            EscalationDecision::Unresolved(e) => {
                errors.push(format!("owned child escalation probe: {e}"));
            }
        }
        // A failed probe grants no signal authority. Continue bounded observation:
        // a later Ok(Some) reaps, or a later Ok(None) is the first positive
        // still-unreaped observation that can authorize signaling.
        let reap_deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let (mut reap_error_count, mut first_reap_error) = (0usize, None);
        while status.is_none() && std::time::Instant::now() < reap_deadline {
            let probe = if persistent_error {
                Err(std::io::Error::from_raw_os_error(libc::ECHILD))
            } else {
                child.try_wait()
            };
            if signal_attempted {
                match probe {
                    Ok(Some(value)) => status = Some(value),
                    Ok(None) => (),
                    Err(e) => {
                        reap_error_count += 1;
                        first_reap_error.get_or_insert(e);
                    }
                }
            } else {
                let probe_was_error = probe.is_err();
                match escalation_decision(probe, || {
                    if intercept_signals {
                        Ok(())
                    } else {
                        child.kill()
                    }
                }) {
                    EscalationDecision::Reaped(value) => status = Some(value),
                    EscalationDecision::Signaled(result) => {
                        signal_on_error_probe |= probe_was_error;
                        signal_attempted = true;
                        if let Err(e) = result {
                            errors.push(format!("owned child kill after positive probe: {e}"));
                        }
                    }
                    EscalationDecision::Unresolved(e) => {
                        reap_error_count += 1;
                        first_reap_error.get_or_insert(e);
                    }
                }
            }
            if status.is_none() {
                std::thread::park_timeout(std::time::Duration::from_millis(2));
            }
        }
        if let Some(first) = first_reap_error {
            errors.push(format!(
                "owned child reap probe failures ({reap_error_count}): {first}"
            ));
        }
        reap_probe_errors = reap_error_count;
        cleanup_deadline_expired = status.is_none() && std::time::Instant::now() >= reap_deadline;
        if status.is_none() {
            errors.push(format!(
                "owned child {} not reaped after bounded cleanup",
                child.id()
            ));
        }
    }
    let reaped = status.is_some();
    let late_notification = if reaped {
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(after_reap)) {
            Ok(late) => late,
            Err(_) => {
                errors.push("after-reap notification panicked".into());
                false
            }
        }
    } else {
        false
    };
    // A descendant could retain a pipe after the child exits. Bound output
    // collection and close only our own pipe handles on expiry.
    let output_deadline = std::time::Instant::now() + std::time::Duration::from_secs(1);
    while (stdout.is_some() || stderr.is_some()) && std::time::Instant::now() < output_deadline {
        drain_pipe(&mut stdout, &mut out, &mut errors);
        drain_pipe(&mut stderr, &mut err, &mut errors);
        if stdout.is_some() || stderr.is_some() {
            std::thread::park_timeout(std::time::Duration::from_millis(2));
        }
    }
    if stdout.is_some() || stderr.is_some() {
        errors.push("child output pipes did not close within bounded wait".into());
    }
    ChildObservation {
        output: status.map(|status| std::process::Output {
            status,
            stdout: out,
            stderr: err,
        }),
        errors,
        signal_attempted,
        signal_on_error_probe,
        reaped,
        late_notification,
        unresolved_child: (!reaped).then(|| UnresolvedChild(Some(child))),
        reap_probe_errors,
        cleanup_deadline_expired,
    }
}

#[test]
fn owned_child_timeout_reaps() {
    use std::os::unix::process::ExitStatusExt;
    let child = std::process::Command::new("sleep")
        .arg("30")
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let observed = wait_owned_child(
        child,
        std::time::Duration::from_millis(25),
        || false,
        false,
        false,
    );
    assert!(
        observed.signal_attempted,
        "hung-child control did not exercise escalation"
    );
    assert!(observed.reaped);
    assert!(observed.errors.is_empty(), "{:?}", observed.errors);
    assert_eq!(
        observed.output.unwrap().status.signal(),
        Some(libc::SIGKILL)
    );
}

#[test]
fn owned_child_reaped_before_late_notification() {
    let child = std::process::Command::new("true")
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    // Keep an unrelated owned child alive while the notification is delayed.
    let mut sentinel = std::process::Command::new("sleep")
        .arg("30")
        .spawn()
        .unwrap();
    let observed = wait_owned_child(
        child,
        std::time::Duration::from_secs(2),
        || {
            let (_sender, receiver) = std::sync::mpsc::channel::<()>();
            matches!(
                receiver.recv_timeout(std::time::Duration::from_millis(10)),
                Err(std::sync::mpsc::RecvTimeoutError::Timeout)
            )
        },
        false,
        false,
    );
    let sentinel_state = sentinel.try_wait();
    let stop = sentinel.kill();
    let reaped = sentinel.wait();
    assert!(
        stop.is_ok() && reaped.is_ok(),
        "sentinel cleanup failed: {stop:?} {reaped:?}"
    );
    let sentinel_alive = sentinel_state.is_ok_and(|status| status.is_none());
    assert!(observed.reaped && observed.late_notification);
    assert!(
        !observed.signal_attempted && sentinel_alive,
        "signaled after reap or hit unrelated sentinel"
    );
    assert!(observed.errors.is_empty(), "{:?}", observed.errors);
    assert!(observed.output.unwrap().status.success());
}

/// Independent request-time expectation from the fixture's published inputs,
/// never from a preparation receipt or the destination being checked.
struct GuardStartExpected {
    identity: String,
    files: BTreeMap<PathBuf, Vec<u8>>,
}

impl GuardStartExpected {
    fn from_publication(dirs: &QumaDirs) -> Self {
        use sha2::Digest;
        let sources = [
            (
                "BepInEx/config/example.cfg",
                dirs.spt_server.join("BepInEx/config/example.cfg"),
            ),
            (
                "BepInEx/patchers/Example.dll",
                dirs.mod_overlay().join("BepInEx/patchers/Example.dll"),
            ),
            (
                "BepInEx/plugins/A-large.dll",
                dirs.mod_overlay().join("BepInEx/plugins/A-large.dll"),
            ),
            (
                "BepInEx/plugins/Example.dll",
                dirs.mod_overlay().join("BepInEx/plugins/Example.dll"),
            ),
            (
                "SPT_Runtime/user/cache/bundles/A57B32FD/example.bundle",
                dirs.mod_overlay()
                    .join("SPT_Runtime/user/mods/Example/bundles/example.bundle"),
            ),
        ];
        let mut files = BTreeMap::new();
        let mut identity = sha2::Sha256::new();
        for (destination, source) in sources {
            let bytes = std::fs::read(&source).unwrap();
            let source_name = if destination.starts_with("SPT_Runtime/user/cache") {
                "SPT_Runtime/user/mods/Example/bundles/example.bundle"
            } else {
                destination
            };
            identity.update(destination.as_bytes());
            identity.update([0]);
            identity.update(source_name.as_bytes());
            identity.update([0]);
            identity.update(format!("{:x}", sha2::Sha256::digest(&bytes)).as_bytes());
            identity.update((bytes.len() as u64).to_le_bytes());
            files.insert(PathBuf::from(destination), bytes);
        }
        Self {
            identity: format!("{:x}", identity.finalize()),
            files,
        }
    }

    fn assert_at_start(&self, dirs: &QumaDirs) {
        use sha2::Digest;
        use std::os::unix::fs::MetadataExt;
        let receipt: serde_json::Value = serde_json::from_slice(
            &std::fs::read(dirs.root.join("headless-policy/client-1/preparation.json"))
                .expect("start before complete receipt"),
        )
        .unwrap();
        let upper = dirs.headless_upper(1);
        let metadata = std::fs::metadata(&upper).unwrap();
        assert_eq!(receipt["version"], 2);
        assert_eq!(receipt["upper_dev"], metadata.dev());
        assert_eq!(receipt["upper_ino"], metadata.ino());
        assert_eq!(receipt["inventory"], self.identity);
        let entries = receipt["files"]
            .as_object()
            .expect("missing receipt entries");
        assert_eq!(entries.len(), self.files.len());
        for (path, expected) in &self.files {
            let name = path.to_str().unwrap();
            let actual = std::fs::read(upper.join(path)).expect("start before complete payload");
            assert_eq!(&actual, expected, "start with wrong payload: {name}");
            let digest = format!("{:x}", sha2::Sha256::digest(expected));
            assert_eq!(entries[name]["digest"], digest, "receipt digest: {name}");
            assert_eq!(
                entries[name]["size"],
                expected.len(),
                "receipt size: {name}"
            );
        }
        println!(
            "guard /start current_inventory={} complete_files={} payload_bytes={}",
            self.identity,
            self.files.len(),
            self.files.values().map(Vec::len).sum::<usize>()
        );
    }
}

pub(crate) fn assert_guard_start_oracle_sensitivity(dirs: &QumaDirs) {
    let expected = GuardStartExpected::from_publication(dirs);
    expected.assert_at_start(dirs);
    let receipt_path = dirs.root.join("headless-policy/client-1/preparation.json");
    let receipt = std::fs::read(&receipt_path).unwrap();
    let mut stale: serde_json::Value = serde_json::from_slice(&receipt).unwrap();
    stale["inventory"] = serde_json::json!("stale-inventory");
    std::fs::write(&receipt_path, serde_json::to_vec(&stale).unwrap()).unwrap();
    let stale_rejected = std::panic::catch_unwind(|| expected.assert_at_start(dirs)).is_err();
    std::fs::write(&receipt_path, &receipt).unwrap();
    let path = dirs.headless_upper(1).join("BepInEx/plugins/Example.dll");
    let original = std::fs::read(&path).unwrap();
    std::fs::write(&path, b"corrupt payload").unwrap();
    let corrupt_rejected = std::panic::catch_unwind(|| expected.assert_at_start(dirs)).is_err();
    std::fs::write(&path, original).unwrap();
    expected.assert_at_start(dirs);
    assert!(
        stale_rejected && corrupt_rejected,
        "request-time oracle accepted invalid evidence"
    );
    println!("guard /start oracle controls: current=accepted stale_receipt=rejected corrupt_payload=rejected");
}

pub(crate) struct Fixture {
    pub dirs: QumaDirs,
    pub manager: ContainerManager,
    pub db: Arc<parking_lot::Mutex<Database>>,
}

pub(crate) fn expect_persistent_fixture_failure(name: &str) {
    let child = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", name, "--nocapture"])
        .env("QUMA_PERSISTENT_FIXTURE_INNER", "1")
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let observed = wait_owned_child(
        child,
        std::time::Duration::from_secs(40),
        || false,
        false,
        false,
    );
    assert!(observed.reaped && observed.errors.is_empty() && !observed.signal_attempted);
    let output = observed.output.unwrap();
    println!(
        "persistent fixture inner_exit={:?}\nINNER STDOUT BEGIN\n{}\nINNER STDOUT END",
        output.status.code(),
        String::from_utf8_lossy(&output.stdout)
    );
    eprintln!(
        "INNER STDERR BEGIN\n{}\nINNER STDERR END",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(output.status.code(), Some(101));
    assert!(String::from_utf8_lossy(&output.stdout)
        .contains("persistent cleanup complete before intended assertion"));
    assert!(String::from_utf8_lossy(&output.stderr)
        .contains("INTENDED persistent helper unresolved after fixture teardown"));
}

pub(crate) async fn empty_manifest_client() -> (wiremock::MockServer, crate::spt::server::SptClient)
{
    use wiremock::{
        matchers::{method, path},
        Mock, MockServer, ResponseTemplate,
    };
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/singleplayer/bundles"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
        .mount(&server)
        .await;
    let client = crate::spt::server::SptClient::for_test_url(&server.uri()).unwrap();
    (server, client)
}

/// Explicit acquiring fixture root: installation authority always precedes P.
pub(crate) fn preparation_guard(
    dirs: &QumaDirs,
    client: u32,
) -> anyhow::Result<super::PreparationGuard> {
    let transition = crate::server_transition::TransitionGuard::try_acquire(dirs)?;
    let policy = super::lifecycle::acquire(dirs, client)?;
    super::PreparationGuard::from_held(dirs, client, transition, policy)
}

/// Populate real native ownership/quarantine for lifecycle-generation tests.
pub(crate) fn seed_generation(f: &Fixture, clients: &[u32]) {
    const REL: &str = "BepInEx/plugins/Excluded.dll";
    let db = f.db.lock();
    let id = db
        .insert_mod(None, None, "Excluded", None, "1", "local", None, None)
        .unwrap();
    db.save_groups_atomic(&[(
        "No Headless".into(),
        "no-headless".into(),
        "optional".into(),
        true,
        vec![id],
    )])
    .unwrap();
    let hash = format!("{:032x}", xxhash_rust::xxh3::xxh3_128(b"published"));
    db.insert_file(id, REL, Some(&hash), Some(9)).unwrap();
    let policy = super::PolicySnapshot::load(&db).unwrap();
    drop(db);
    for root in [f.dirs.headless_base.clone(), f.dirs.mod_overlay()] {
        std::fs::create_dir_all(root.join("BepInEx/plugins")).unwrap();
        std::fs::write(root.join(REL), b"published").unwrap();
    }
    for &client in clients {
        let upper = f.dirs.headless_upper(client);
        std::fs::create_dir_all(upper.join("BepInEx/plugins")).unwrap();
        std::fs::create_dir_all(f.dirs.headless_work(client)).unwrap();
        std::fs::write(upper.join(REL), b"published").unwrap();
        let guard = preparation_guard(&f.dirs, client).unwrap();
        super::reconcile_private_overlay(&f.dirs, &policy, client, &guard).unwrap();
        let journal: serde_json::Value = serde_json::from_slice(
            &std::fs::read(
                f.dirs
                    .root
                    .join(format!("headless-policy/client-{client}/journal.json")),
            )
            .unwrap(),
        )
        .unwrap();
        assert!(journal["entries"][REL]["mask"].is_object());
    }
}

/// Real production orchestration in an isolated child; only the external Docker
/// HTTP boundary is simulated. Every start verifies reconciliation and lock hold.
pub(crate) fn run<F, Fut>(name: &str, case: &str, body: F)
where
    F: FnOnce(Fixture) -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    // The production inventory loader's existing test-fixture gate admits
    // diagnostic cases to its real HTTP path. Keep the public descriptor ID
    // while using that gate only for this owned child.
    let child_case = if case.starts_with("descriptor-") {
        format!("diagnostic-publication-{case}")
    } else {
        case.to_owned()
    };
    if let Some(root) = std::env::var_os("QUMA_TASK2_ROOT") {
        if std::env::var("QUMA_TASK2_CASE").as_deref() != Ok(child_case.as_str()) {
            return;
        }
        let dirs = QumaDirs::from_root(root.into());
        let db = Arc::new(parking_lot::Mutex::new(
            Database::open(&dirs.db_path()).unwrap(),
        ));
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(body(Fixture {
            dirs,
            manager: ContainerManager::new(1).unwrap(),
            db,
        }));
        if case.ends_with("-persistent-error") {
            // Cooperative EOF hold with an independent safety bound. The actual
            // helper still executes every probe through its ten-second deadline.
            let mut event = libc::pollfd {
                fd: libc::STDIN_FILENO,
                events: libc::POLLIN,
                revents: 0,
            };
            let _ = unsafe { libc::poll(&mut event, 1, 30_000) };
        }
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let dirs = QumaDirs::from_root(tmp.path().to_owned());
    for p in [
        dirs.headless_base.clone(),
        dirs.headless_upper(1),
        dirs.headless_work(1),
        dirs.mod_overlay(),
    ] {
        std::fs::create_dir_all(p).unwrap();
    }
    let db = Database::open(&dirs.db_path()).unwrap();
    drop(db);
    if ["preconfigured", "payload-cold", "tick-create"].contains(&case) {
        let cfg = dirs
            .headless_upper(1)
            .join("BepInEx/config/com.fika.core.cfg");
        std::fs::create_dir_all(cfg.parent().unwrap()).unwrap();
        std::fs::write(cfg, "[Network]\nUDPPort = 0\n").unwrap();
    }
    let cold = case.starts_with("cold-publication-");
    let cold_expected = cold.then(|| {
        std::fs::create_dir_all(dirs.headless_wine_prefix(1)).unwrap();
        let expected = publication::cold::ColdStartExpected::capture(&dirs);
        expected.witness(&case, "pre-setup", None);
        expected
    });
    let publication =
        case.starts_with("diagnostic-publication-") || case.starts_with("descriptor-") || cold;
    let diagnostic = case.starts_with("diagnostic-") && !publication;
    let diagnostic_running = diagnostic && case.contains("-running-");
    let diagnostic_full = diagnostic && case.contains("-full-");
    let diagnostic_injection = if case.ends_with("-upper") {
        "upper"
    } else if case.ends_with("-journal") {
        "journal"
    } else {
        "stable"
    };
    let mut diagnostic_manifest = diagnostic.then(|| {
        if diagnostic_full {
            ManifestServer::start_publication()
        } else {
            ManifestServer::start()
        }
    });
    // Keep the WAL writer connection open so the read-only CLI has valid sidecars.
    let diagnostic_db = diagnostic.then(|| {
        Arc::new(parking_lot::Mutex::new(
            Database::open(&dirs.db_path()).unwrap(),
        ))
    });
    if let Some(server) = &diagnostic_manifest {
        let mut config = crate::config::Config::default();
        config.server_host = Some("127.0.0.1".into());
        config.server_port = Some(server.port);
        if diagnostic_full {
            config.server_container = Some("diagnostic-spt".into());
        }
        config.save(&dirs.config_path()).unwrap();
        for (path, bytes) in [
            ("BepInEx/plugins/Example.dll", b"plugin".as_slice()),
            ("BepInEx/patchers/Example.dll", b"patcher".as_slice()),
            (
                "SPT_Runtime/user/mods/Example/bundles/example.bundle",
                b"bundle".as_slice(),
            ),
        ] {
            let p = dirs.mod_overlay().join(path);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, bytes).unwrap();
        }
        if diagnostic_full {
            let runtime = dirs.spt_server.join("SPT_Runtime");
            std::fs::create_dir_all(runtime.join("SPT_Data/configs")).unwrap();
            std::fs::write(
                runtime.join("SPT_Data/configs/core.json"),
                r#"{"compatibleTarkovVersion":"0.16.9-40743"}"#,
            )
            .unwrap();
            std::fs::write(
                runtime.join("SPT.Server.deps.json"),
                r#"{"libraries":{"SPT.Server/4.1.6-RELEASE":{}}}"#,
            )
            .unwrap();
            std::fs::write(
                dirs.mod_overlay()
                    .join("SPT_Runtime/user/mods/Example/bundles.json"),
                br#"{"manifest":[{"key":"example.bundle"}]}"#,
            )
            .unwrap();
        }
        let p = dirs.spt_server.join("BepInEx/config/example.cfg");
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, b"server default").unwrap();
        let f = Fixture {
            dirs: dirs.clone(),
            manager: ContainerManager::new(1).unwrap(),
            db: diagnostic_db.as_ref().unwrap().clone(),
        };
        if !case.ends_with("-missing") {
            seed_generation(&f, &[1]);
        }
        std::fs::write(
            dirs.headless_upper(1).join("original-sentinel"),
            b"original",
        )
        .unwrap();
        let profile = dirs.headless_upper(1).join("user/profiles/profile.json");
        std::fs::create_dir_all(profile.parent().unwrap()).unwrap();
        std::fs::write(profile, b"profile").unwrap();
        if case.ends_with("-missing") {
            let match_path = dirs.headless_upper(1).join("BepInEx/plugins/Example.dll");
            std::fs::create_dir_all(match_path.parent().unwrap()).unwrap();
            std::fs::write(match_path, b"plugin").unwrap();
        }
        let wine = dirs.headless_overlay(1).join("wine-prefix/user.reg");
        std::fs::create_dir_all(wine.parent().unwrap()).unwrap();
        std::fs::write(wine, b"wine").unwrap();
        for (relative, bytes) in [
            ("unrelated/private.txt", b"private".as_slice()),
            ("queue/queued.txt", b"queued".as_slice()),
            ("spt-server/shared-publication.txt", b"shared".as_slice()),
        ] {
            let p = dirs.root.join(relative);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, bytes).unwrap();
        }
        if !case.ends_with("-missing") {
            let rt = tokio::runtime::Runtime::new().unwrap();
            let policy =
                super::PolicySnapshot::load(&diagnostic_db.as_ref().unwrap().lock()).unwrap();
            let inventory = rt
                .block_on(crate::headless::provisioning::load_inventory(
                    &dirs,
                    &crate::spt::server::SptClient::new("127.0.0.1", server.port).unwrap(),
                    &policy,
                ))
                .unwrap();
            let guard = preparation_guard(&dirs, 1).unwrap();
            let prepared = crate::headless::provisioning::prepare_private_client(
                &dirs,
                &policy,
                1,
                &guard,
                &inventory,
                crate::headless::provisioning::VerificationMode::Full,
            )
            .unwrap();
            assert_eq!(prepared.completed, 4, "warm fixture failed to prepare");
            drop(guard);
            server.requests.store(0, Ordering::SeqCst);
        }
    }
    if case == "cancel" {
        use std::os::unix::fs::PermissionsExt;
        let bin = tmp.path().join("bin");
        std::fs::create_dir(&bin).unwrap();
        let script = bin.join("fuse-overlayfs");
        std::fs::write(&script,"#!/bin/sh\n: > \"$QUMA_TASK2_ROOT/entered\"\nwhile [ ! -f \"$QUMA_TASK2_ROOT/release\" ]; do sleep 0.01; done\nexec /usr/bin/fuse-overlayfs \"$@\"\n").unwrap();
        std::fs::set_permissions(script, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    let socket = tmp.path().join("docker.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    listener.set_nonblocking(true).unwrap();
    let done = Arc::new(AtomicBool::new(false));
    let stop = done.clone();
    let calls = Arc::new(std::sync::Mutex::new(Vec::new()));
    let recorded = calls.clone();
    let cold_stop_snapshot = Arc::new(std::sync::Mutex::new(None));
    let record_cold_stop = cold_stop_snapshot.clone();
    let scenario = case.to_owned();
    let root = tmp.path().to_owned();
    let (barrier_entered, barrier_seen) = std::sync::mpsc::sync_channel(1);
    let (barrier_release, barrier_wait) = std::sync::mpsc::sync_channel::<()>(1);
    if [
        "payload-cold",
        "tick-running",
        "tick-create",
        "guard-copy",
        "guard-resume",
    ]
    .contains(&case)
    {
        for (path, bytes) in [
            ("BepInEx/plugins/Example.dll", b"plugin".as_slice()),
            ("BepInEx/patchers/Example.dll", b"patcher".as_slice()),
            (
                "SPT_Runtime/user/mods/Example/bundles/example.bundle",
                b"bundle".as_slice(),
            ),
        ] {
            let target = dirs.mod_overlay().join(path);
            std::fs::create_dir_all(target.parent().unwrap()).unwrap();
            std::fs::write(target, bytes).unwrap();
        }
        let default = dirs.spt_server.join("BepInEx/config/example.cfg");
        std::fs::create_dir_all(default.parent().unwrap()).unwrap();
        std::fs::write(default, b"server default").unwrap();
        if case.starts_with("guard-") {
            std::fs::write(
                dirs.mod_overlay().join("BepInEx/plugins/A-large.dll"),
                vec![0x5a; 192 * 1024],
            )
            .unwrap();
        }
    }
    let guard_expected = case
        .starts_with("guard-")
        .then(|| GuardStartExpected::from_publication(&dirs));
    if guard_expected.is_some() {
        let cfg = dirs
            .headless_upper(1)
            .join("BepInEx/config/com.fika.core.cfg");
        std::fs::create_dir_all(cfg.parent().unwrap()).unwrap();
        std::fs::write(cfg, b"[Network]\nUDPPort = 0\n").unwrap();
    }
    let join = std::thread::spawn(move || {
        let dirs = QumaDirs::from_root(root);
        let tick_running = scenario == "tick-running";
        let mut created = tick_running
            || scenario.starts_with("guard-")
            || scenario.starts_with("diagnostic-publication-");
        let mut running = scenario.starts_with("memory") || tick_running || diagnostic_running;
        let mut starts = usize::from(
            tick_running
                || scenario.starts_with("guard-")
                || scenario.starts_with("diagnostic-publication-"),
        );
        let mut inspects = 0;
        let mut diagnostic_inspects = 0;
        let mut cold_expected = cold_expected;
        let mut cold_record: Option<publication::cold::ColdDockerRecord> = None;
        let mut cold_deleted = false;
        let private_running_control =
            scenario == "diagnostic-publication-owned-publisher-private-running";
        let startup = scenario.starts_with("diagnostic-publication-startup-");
        let stale = matches!(
            scenario.as_str(),
            "diagnostic-publication-startup-stale" | "diagnostic-publication-startup-scale-zero"
        );
        let policy_reload = matches!(
            scenario.as_str(),
            "diagnostic-publication-startup-policy-reload"
                | "diagnostic-publication-startup-converging-exit"
                | "diagnostic-publication-startup-prep-converge"
        );
        let shrink = scenario == "diagnostic-publication-startup-shrink";
        let mut fail_second_wait = shrink;
        running |= stale || policy_reload || shrink;
        let mut pending_waits: Vec<std::os::unix::net::UnixStream> = Vec::new();
        let mut pending_stats: Option<std::os::unix::net::UnixStream> = None;
        while !stop.load(Ordering::SeqCst) {
            if (stale || policy_reload || scenario == "diagnostic-publication-startup-clean-exit")
                && running
                && !pending_waits.is_empty()
                && dirs.root.join("release-exit").exists()
            {
                std::fs::remove_file(dirs.root.join("release-exit")).unwrap();
                running = false;
                for mut waiter in pending_waits.drain(..) {
                    waiter.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 16\r\nConnection: close\r\n\r\n{\"StatusCode\":0}").unwrap();
                }
            }
            if stale && dirs.root.join("release-stats").exists() {
                if let Some(mut stats) = pending_stats.take() {
                    stats.write_all(b"HTTP/1.1 503 Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").unwrap();
                }
            }
            let (mut stream, _) = match listener.accept() {
                Ok(s) => s,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(std::time::Duration::from_millis(2));
                    continue;
                }
                Err(e) => panic!("{e}"),
            };
            stream
                .set_read_timeout(Some(std::time::Duration::from_secs(10)))
                .unwrap();
            let mut request = Vec::new();
            let mut buf = [0; 4096];
            let header_end = loop {
                let n = stream.read(&mut buf).unwrap();
                if n == 0 {
                    break request.len();
                }
                request.extend_from_slice(&buf[..n]);
                if let Some(pos) = request.windows(4).position(|b| b == b"\r\n\r\n") {
                    break pos + 4;
                }
            };
            let header = String::from_utf8_lossy(&request[..header_end]).to_string();
            let length = header
                .lines()
                .find_map(|s| {
                    s.to_ascii_lowercase()
                        .strip_prefix("content-length:")
                        .and_then(|v| v.trim().parse::<usize>().ok())
                })
                .unwrap_or(0);
            while request.len() < header_end + length {
                let n = stream.read(&mut buf).unwrap();
                if n == 0 {
                    break;
                }
                request.extend_from_slice(&buf[..n]);
            }
            let line = header.lines().next().unwrap_or("").to_owned();
            recorded.lock().unwrap().push(line.clone());
            if scenario.starts_with("guard-")
                || scenario.starts_with("diagnostic-publication-")
                || scenario.starts_with("cold-publication-")
                || scenario.starts_with("descriptor-")
            {
                use std::fs::OpenOptions;
                writeln!(
                    OpenOptions::new()
                        .create(true)
                        .append(true)
                        .open(dirs.root.join("docker-requests.log"))
                        .unwrap(),
                    "{line}"
                )
                .unwrap();
            }
            let mut code = 200;
            let payload = if shrink && line.contains("/fika-headless-2/json") {
                serde_json::json!({"Id":"second","Name":"/fika-headless-2","State":{"Status":"running","Running":true,"Paused":false,"Restarting":false,"Pid":456}}).to_string()
            } else if shrink && line.contains("/fika-headless-2/wait") && fail_second_wait {
                fail_second_wait = false;
                code = 500;
                r#"{"message":"controlled wait error"}"#.into()
            } else if scenario.starts_with("generation-") && line.contains("/version") {
                // Bound whole convergence before external image/Fika acquisition.
                "{\"Version\":\"3.0\"}".into()
            } else if scenario.starts_with("generation-") && line.contains("/containers/json") {
                "[{\"Id\":\"owned-id\",\"Names\":[\"/fika-headless-1\"]}]".into()
            } else if scenario.starts_with("generation-") && line.starts_with("DELETE ") {
                created = false;
                running = false;
                code = 204;
                String::new()
            } else if scenario.starts_with("cold-publication-") && line.starts_with("DELETE ") {
                assert!(
                    matches!(
                        scenario.strip_prefix("cold-publication-"),
                        Some(
                            "owned-cold-managed-source-missing"
                                | "owned-cold-managed-source-mismatch"
                                | "owned-cold-first-manifest-invalid"
                        )
                    ),
                    "cold deletion outside pre-first-boot refusal: {line}"
                );
                assert_eq!(
                    line, "DELETE /containers/owned-id?v=false&force=false&link=false HTTP/1.1",
                    "cold rollback must use original ID and safe flags"
                );
                assert!(
                    created && !running && starts == 0 && !cold_deleted,
                    "cold rollback outside never-started owned state"
                );
                assert_eq!(
                    cold_record.as_ref().expect("cold delete without record").id,
                    "owned-id"
                );
                publication::cold::held(&dirs, "delete-request");
                publication::cold::wine_witness(&dirs, &scenario, "delete-request");
                created = false;
                cold_deleted = true;
                code = 204;
                String::new()
            } else if scenario.starts_with("cold-publication-")
                && cold_deleted
                && matches!(
                    line.as_str(),
                    "GET /containers/owned-id/json HTTP/1.1"
                        | "GET /containers/fika-headless-1/json HTTP/1.1"
                )
            {
                code = 404;
                "{\"message\":\"No such container: owned-id\"}".into()
            } else if line.contains("/create?") {
                if scenario.starts_with("cold-publication-") {
                    assert!(
                        !created && starts == 0 && !running && !cold_deleted,
                        "cold create was not one-shot"
                    );
                    assert!(
                        !dirs
                            .headless_upper(1)
                            .join("BepInEx/config/com.fika.core.cfg")
                            .exists(),
                        "cold fixture preconfigured Fika"
                    );
                    publication::cold::held(&dirs, "create-request");
                }
                let request: serde_json::Value =
                    serde_json::from_slice(&request[header_end..]).unwrap();
                assert!(request["HostConfig"]["Binds"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|b| b.as_str().unwrap().contains(":/opt/tarkov:O,")));
                if scenario.starts_with("cold-publication-") {
                    let expected = cold_expected.as_mut().unwrap();
                    expected.admit_create(&dirs, &line, &request).unwrap();
                    expected.witness(&scenario, "create-admission", None);
                    publication::cold::wine_witness(&dirs, &scenario, "create-admission");
                }
                created = true;
                let response = "{\"Id\":\"owned-id\",\"Warnings\":[]}".to_owned();
                if scenario.starts_with("cold-publication-") {
                    cold_record = Some(
                        cold_expected
                            .as_mut()
                            .unwrap()
                            .record_create(&dirs, &line, &request, &response),
                    );
                    cold_expected.as_ref().unwrap().witness(
                        &scenario,
                        "create-response",
                        cold_record.as_ref(),
                    );
                    println!(
                        "COLD_CREATE_BINDING id={} game={} wine={}",
                        cold_record.as_ref().unwrap().id,
                        cold_record.as_ref().unwrap().game_bind,
                        cold_record.as_ref().unwrap().wine_bind
                    );
                }
                response
            } else if scenario == "diagnostic-publication-startup-unknown"
                && line.contains("/json")
                && dirs.root.join("inspect-state.json").exists()
            {
                let state: serde_json::Value = serde_json::from_slice(
                    &std::fs::read(dirs.root.join("inspect-state.json")).unwrap(),
                )
                .unwrap();
                serde_json::json!({"Id":"owned-id", "Name":"/fika-headless-1", "State":state})
                    .to_string()
            } else if diagnostic_full && line == "GET /containers/diagnostic-spt/json HTTP/1.1" {
                serde_json::json!({"Id":"a".repeat(64),"Config":{"Labels":{"managed-by":"quma"}},"State":{"Status":"running","Running":true,"Paused":false,"Restarting":false,"StartedAt":"2026-12-13T10:00:00Z"},"HostConfig":{"Binds":[format!("{}:/opt/server:rw,Z",dirs.spt_runtime().display())]},"Mounts":[]}).to_string()
            } else if line.contains("/json") {
                inspects += 1;
                if scenario.starts_with("diagnostic-")
                    && !private_running_control
                    && !startup
                    && inspects == if diagnostic_running { 2 } else { 3 }
                {
                    barrier_entered.send(()).unwrap();
                    let _ = barrier_wait.recv_timeout(std::time::Duration::from_secs(10));
                }
                if scenario == "tick-running" && dirs.root.join("check-replace").exists() {
                    diagnostic_inspects += 1;
                }
                if scenario == "backing-replace" && inspects == 2 {
                    let old = dirs.headless_upper(1);
                    std::fs::rename(&old, dirs.root.join("original-upper")).unwrap();
                    std::fs::create_dir(&old).unwrap();
                    std::fs::write(old.join("replacement-sentinel"), b"replacement").unwrap();
                }
                let status = if running {
                    "running"
                } else if created && starts == 0 {
                    "created"
                } else {
                    "exited"
                };
                let binds = if created && starts == 0 && !scenario.starts_with("diagnostic-") {
                    vec![]
                } else if scenario.starts_with("cold-publication-") {
                    let current = cold_record.as_ref().expect("cold inspect without record");
                    vec![current.game_bind.clone(), current.wine_bind.clone()]
                } else if private_running_control {
                    vec![
                        format!(
                            "{}:/opt/tarkov:O,upperdir={},workdir={}",
                            dirs.headless_base.display(),
                            dirs.headless_upper(1).display(),
                            dirs.headless_work(1).display()
                        ),
                        format!("{}:/.wine:rw,Z", dirs.headless_wine_prefix(1).display()),
                    ]
                } else {
                    vec![format!(
                        "{}:/opt/tarkov:O,upperdir={},workdir={}",
                        dirs.headless_base.display(),
                        dirs.headless_upper(1).display(),
                        dirs.headless_work(1).display()
                    )]
                };
                let id = if scenario.starts_with("cold-publication-") {
                    cold_record
                        .as_ref()
                        .expect("cold inspect without record")
                        .id
                        .as_str()
                } else if (scenario == "wrong-id" && created) || diagnostic_inspects >= 2 {
                    "foreign-id"
                } else {
                    "owned-id"
                };
                serde_json::json!({"Id":id,"Name":"/fika-headless-1","Config":{"Labels":{"managed-by":"quma","quma.managed-by":"quartermaster-clients","quma.client.index":"1"},"Env":["PROFILE_ID=profile"]},"State":{"Status":status,"Running":running,"Paused":false,"Restarting":false,"Pid":if running{123}else{0}},"HostConfig":{"Binds":binds},"Mounts":[]}).to_string()
            } else if private_running_control
                && (line.contains("/restart") || (line.contains("/start") && starts != 1))
            {
                // Only this new control lets forbidden repeat lifecycle requests
                // reach its exact trace oracle instead of panicking the SDK actor.
                if line.contains("/start") {
                    starts += 1;
                }
                running = true;
                code = 204;
                String::new()
            } else if line.contains("/start") {
                if scenario.starts_with("cold-publication-") {
                    assert!(
                        created && !running && starts < 2,
                        "cold start without owned stopped client"
                    );
                    cold_expected
                        .as_ref()
                        .unwrap()
                        .assert_at_start(
                            &dirs,
                            &line,
                            cold_record.as_ref().unwrap(),
                            created,
                            running,
                            starts,
                        )
                        .unwrap_or_else(|e| panic!("cold start original binding: {e}"));
                    cold_expected.as_ref().unwrap().witness(
                        &scenario,
                        if starts == 0 {
                            "first-start"
                        } else {
                            "final-start"
                        },
                        cold_record.as_ref(),
                    );
                    publication::cold::wine_witness(
                        &dirs,
                        &scenario,
                        if starts == 0 {
                            "first-start"
                        } else {
                            "final-start"
                        },
                    );
                    println!(
                        "COLD_ORIGINAL_BINDING phase={} id={} roots=5 game=true wine=true",
                        starts + 1,
                        cold_record.as_ref().unwrap().id
                    );
                    publication::cold::assert_start(&dirs, starts);
                }
                if scenario.starts_with("diagnostic-publication-") {
                    assert!(
                        created
                            && !running
                            && (starts == 1
                                || ((scenario.starts_with("diagnostic-publication-manifest-")
                                    || scenario.starts_with("diagnostic-publication-filtered-")
                                    || scenario.starts_with("diagnostic-publication-namespace-")
                                    || scenario.starts_with("diagnostic-publication-ownership-")
                                    || scenario == "diagnostic-publication-startup-clean-exit"
                                    || scenario == "diagnostic-publication-nested-owned")
                                    && starts == 2)),
                        "publication must start original exited bound client"
                    );
                    if scenario == "diagnostic-publication-nested" {
                        publication::assert_nested_request_time(&dirs, None);
                    } else if scenario == "diagnostic-publication-nested-owned" {
                        publication::assert_nested_request_time(&dirs, Some(starts == 2));
                    } else if scenario.starts_with("diagnostic-publication-owned-") {
                        publication::assert_owned_request_time(&dirs, &scenario);
                    } else if scenario.starts_with("diagnostic-publication-ownership-") {
                        publication::ownership::assert_request_time(&dirs, &scenario, starts == 2);
                    } else if scenario.starts_with("diagnostic-publication-namespace-") {
                        publication::namespace::assert_request_time(&dirs, &scenario);
                    } else if scenario.starts_with("diagnostic-publication-filtered-") {
                        publication::assert_filtered_request_time(&dirs);
                    } else {
                        publication::assert_request_time(&dirs);
                    }
                }
                if scenario.starts_with("descriptor-") {
                    publication::namespace::assert_descriptor_start(&dirs);
                }
                if let Some(expected) = &guard_expected {
                    expected.assert_at_start(&dirs);
                    assert_eq!(
                        std::fs::read(
                            dirs.headless_upper(1)
                                .join("BepInEx/config/com.fika.core.cfg")
                        )
                        .unwrap(),
                        b"[Network]\nUDPPort = 0\n",
                        "start changed per-client network config"
                    );
                }
                if scenario == "payload-cold" || scenario == "tick-create" {
                    let upper = dirs.headless_upper(1);
                    for (path, bytes) in [
                        ("BepInEx/plugins/Example.dll", b"plugin".as_slice()),
                        ("BepInEx/patchers/Example.dll", b"patcher".as_slice()),
                        ("BepInEx/config/example.cfg", b"server default".as_slice()),
                        (
                            "SPT_Runtime/user/cache/bundles/A57B32FD/example.bundle",
                            b"bundle".as_slice(),
                        ),
                    ] {
                        assert_eq!(
                            std::fs::read(upper.join(path)).unwrap_or_default(),
                            bytes,
                            "first start lacks effective {path}"
                        );
                    }
                }
                assert!(
                    dirs.root.join("headless-policy/client-1").is_dir(),
                    "start before preparation"
                );
                if scenario == "native" || scenario.starts_with("generation-") {
                    let journal = std::fs::read_to_string(
                        dirs.root.join("headless-policy/client-1/journal.json"),
                    )
                    .unwrap();
                    assert!(
                        journal.contains("hidden"),
                        "native exclusion unfinished at start"
                    );
                }
                if scenario.starts_with("cold-publication-") {
                    publication::cold::held(&dirs, "start-request");
                } else {
                    assert!(
                        super::PolicyOperationGuard::acquire(&dirs, 1).is_err(),
                        "start without operation guard"
                    );
                }
                starts += 1;
                if scenario == "boot-policy-change" && starts == 1 {
                    Database::open(&dirs.db_path())
                        .unwrap()
                        .conn()
                        .execute("DROP TABLE mod_groups", [])
                        .unwrap();
                }
                running = true;
                code = 204;
                if !scenario.starts_with("guard-")
                    && !scenario.starts_with("diagnostic-publication-")
                    && !scenario.starts_with("descriptor-")
                    && !(scenario.starts_with("cold-publication-") && starts == 2)
                {
                    let cfg = dirs
                        .headless_upper(1)
                        .join("BepInEx/config/com.fika.core.cfg");
                    if scenario.starts_with("cold-publication-") {
                        assert!(!cfg.exists(), "cold first start already has Fika config");
                    }
                    std::fs::create_dir_all(cfg.parent().unwrap()).unwrap();
                    std::fs::write(
                        cfg,
                        if scenario.starts_with("cold-publication-") {
                            publication::cold::GENERATED
                        } else {
                            b"[Network]\nUDPPort = 0\n"
                        },
                    )
                    .unwrap();
                }
                String::new()
            } else if line.contains("/stop") {
                if scenario.starts_with("cold-publication-") {
                    assert!(
                        created && running && starts == 1,
                        "cold stop outside first boot"
                    );
                    publication::cold::held(&dirs, "stop-request");
                    publication::cold::wine_witness(&dirs, &scenario, "stop-request");
                    assert_eq!(
                        std::fs::read(
                            dirs.headless_upper(1)
                                .join("BepInEx/config/com.fika.core.cfg")
                        )
                        .unwrap(),
                        publication::cold::GENERATED
                    );
                    if scenario.ends_with("second-manifest-invalid") {
                        std::fs::write(
                            dirs.root.join("cold-second-invalid"),
                            b"second response invalid",
                        )
                        .unwrap();
                    } else if scenario.ends_with("between-boots-invalid-policy") {
                        Database::open(&dirs.db_path())
                            .unwrap()
                            .conn()
                            .execute("DROP TABLE mod_groups", [])
                            .unwrap();
                    }
                    *record_cold_stop.lock().unwrap() =
                        Some(publication::cold::protected_without_fika(&dirs));
                }
                code = if startup && !running { 304 } else { 204 };
                running = false;
                String::new()
            } else if stale
                && line.contains("/stats")
                && dirs.root.join("hold-stats").exists()
                && !dirs.root.join("release-stats").exists()
            {
                pending_stats = Some(stream);
                std::fs::write(dirs.root.join("stats-parked"), b"").unwrap();
                continue;
            } else if scenario == "diagnostic-publication-startup-converging-exit"
                && !running
                && line.contains("/wait")
            {
                std::fs::write(dirs.root.join("repeated-stopped-wait"), b"").unwrap();
                pending_waits.push(stream);
                continue;
            } else if (startup || tick_running) && running && line.contains("/wait") {
                // A running container cannot emit an exit while its inspect response
                // still reports running. Keep handling control requests until it exits.
                pending_waits.push(stream);
                if scenario == "diagnostic-publication-startup-competing" {
                    std::fs::write(dirs.root.join("watching-competitor"), b"").unwrap();
                }
                if policy_reload {
                    std::fs::write(dirs.root.join("wait-pending"), b"").unwrap();
                }
                continue;
            } else if line.contains("/wait") {
                if scenario == "crash" {
                    "{\"StatusCode\":1,\"Error\":{\"Message\":\"crash\"}}".into()
                } else {
                    "{\"StatusCode\":0}".into()
                }
            } else {
                code = 500;
                "{\"message\":\"unexpected API\"}".into()
            };
            let _=write!(stream,"HTTP/1.1 {code} Result\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",payload.len());
        }
        if scenario.starts_with("cold-publication-") {
            cold_expected
                .as_ref()
                .unwrap()
                .assert_after_outcome(&dirs, &scenario);
            publication::cold::wine_witness(&dirs, &scenario, "after-outcome");
        }
    });
    let before_check = diagnostic.then(|| diagnostic_snapshot(&dirs.root));
    let mut command = std::process::Command::new(std::env::current_exe().unwrap());
    if case == "diagnostic-publication-startup-env-manual" {
        command.env("QUMA_HEADLESS_RESTART_POLICY", "manual");
    } else if case.starts_with("diagnostic-publication-startup-") {
        command.env_remove("QUMA_HEADLESS_RESTART_POLICY");
    }
    let mut child = command
        .args(["--exact", name, "--nocapture"])
        .env("QUMA_TASK2_ROOT", tmp.path())
        .env("QUMA_TASK2_CASE", &child_case)
        .env(
            "PATH",
            format!(
                "{}:{}",
                tmp.path().join("bin").display(),
                std::env::var("PATH").unwrap()
            ),
        )
        .env("DOCKER_HOST", format!("unix://{}", socket.display()))
        .stdin(if case.ends_with("-persistent-error") {
            std::process::Stdio::piped()
        } else {
            std::process::Stdio::null()
        })
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let mut barrier_observation = Ok(());
    let mut after_actor = None;
    if diagnostic {
        if barrier_seen
            .recv_timeout(std::time::Duration::from_secs(8))
            .is_err()
        {
            barrier_observation = Err("final inspect request did not arrive".to_string());
        } else {
            // An actor/parser/snapshot panic is an observation, not permission
            // to skip release, child reaping and the two server joins.
            let observed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                if case.ends_with("-actor-failure") {
                    return std::fs::read(dirs.root.join("actor-observation-missing"))
                        .map(|_| ())
                        .map_err(|e| format!("controlled actor read: {e}"));
                }
                if diagnostic_injection == "upper" {
                    use std::os::unix::fs::MetadataExt;
                    let upper = dirs.headless_upper(1);
                    let original = dirs.root.join("retained-original-upper");
                    std::fs::rename(&upper, &original).unwrap();
                    std::fs::create_dir(&upper).unwrap();
                    std::fs::write(upper.join("replacement-sentinel"), b"replacement").unwrap();
                    let a = std::fs::metadata(&original).unwrap();
                    let b = std::fs::metadata(&upper).unwrap();
                    if (a.dev(), a.ino()) == (b.dev(), b.ino()) {
                        barrier_observation = Err("upper replacement retained identity".into());
                    }
                } else if diagnostic_injection == "journal" {
                    use std::os::unix::fs::MetadataExt;
                    let backing = [dirs.headless_overlay(1), dirs.headless_upper(1)];
                    let identities: Vec<_> = backing
                        .iter()
                        .map(|p| {
                            let m = std::fs::metadata(p).unwrap();
                            (m.dev(), m.ino())
                        })
                        .collect();
                    let path = dirs.root.join("headless-policy/client-1/journal.json");
                    let generation_before =
                        super::reconcile::diagnostic_generation(&dirs, 1).unwrap();
                    let mut journal: serde_json::Value =
                        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
                    journal["entries"].as_object_mut().unwrap().insert(
                    "BepInEx/plugins/previous.dll".into(),
                    serde_json::json!({"phase":"retired","original_hash":null,"mask":null,"restored_hash":null}),
                );
                    std::fs::write(&path, serde_json::to_vec(&journal).unwrap()).unwrap();
                    match super::reconcile::diagnostic_generation(&dirs, 1) {
                        Ok(current) if current != generation_before => (),
                        _ => {
                            barrier_observation =
                                Err("reader did not accept semantic journal drift".into())
                        }
                    }
                    let current: Vec<_> = backing
                        .iter()
                        .map(|p| {
                            let m = std::fs::metadata(p).unwrap();
                            (m.dev(), m.ino())
                        })
                        .collect();
                    if identities != current {
                        barrier_observation =
                            Err("journal actor changed backing identities".into());
                    }
                }
                after_actor = Some(diagnostic_snapshot(&dirs.root));
                if diagnostic_injection == "stable" && before_check.as_ref() != after_actor.as_ref()
                {
                    return Err("stable fixture changed before release".into());
                }
                Ok(())
            }));
            match observed {
                Ok(Ok(())) => (),
                Ok(Err(error)) => barrier_observation = Err(error),
                Err(panic) => {
                    barrier_observation = Err(format!(
                        "actor or snapshot panicked: {}",
                        panic
                            .downcast_ref::<String>()
                            .map(String::as_str)
                            .or_else(|| panic.downcast_ref::<&str>().copied())
                            .unwrap_or("non-string panic")
                    ));
                }
            }
        }
    }
    // Release before joining; an actor failure cannot strand the final response.
    drop(barrier_release);
    let late_case = case.ends_with("-late-result");
    let persistent_case = case.ends_with("-persistent-error");
    let mut containment = persistent_case.then(|| ContainedChild::acquire(&mut child, false));
    let authenticated_live = containment
        .as_ref()
        .and_then(|c| c.as_ref().ok())
        .map(ContainedChild::live);
    let inject_persistent = matches!(authenticated_live, Some(Ok(true)));
    let mut observed_child = wait_owned_child_controlled(
        child,
        std::time::Duration::from_secs(15),
        || {
            if !late_case {
                return false;
            }
            // Only after the sole owner has reaped: a delayed notification cannot
            // create authority to signal the now-unowned numeric PID.
            let (_sender, receiver) = std::sync::mpsc::channel::<()>();
            matches!(
                receiver.recv_timeout(std::time::Duration::from_millis(10)),
                Err(std::sync::mpsc::RecvTimeoutError::Timeout)
            )
        },
        case.ends_with("-output-failure"),
        case.ends_with("-wait-failure") || inject_persistent,
        inject_persistent,
        persistent_case,
    );
    done.store(true, Ordering::SeqCst);
    let docker_join = join.join();
    if cold
        && (case.ends_with("second-manifest-invalid")
            || case.ends_with("between-boots-invalid-policy"))
        && docker_join.is_ok()
    {
        let after = publication::cold::protected_without_fika(&dirs);
        assert_eq!(
            cold_stop_snapshot.lock().unwrap().as_ref(),
            Some(&after),
            "cold refusal changed protected state after deliberate stop-boundary input change"
        );
        println!("COLD_STOP_PRESERVATION id={case} anchored_after_change=true entries={} identities={:?}", after.0.len(), after.1);
    }
    if diagnostic {
        let after = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            diagnostic_snapshot(&dirs.root)
        }));
        if barrier_observation.is_ok() {
            match after {
                Ok(after) if after_actor.as_ref() == Some(&after) => (),
                Ok(_) => {
                    barrier_observation =
                        Err("check modified actor-intended protected state".into())
                }
                Err(_) => {
                    barrier_observation = Err("post-check protected snapshot panicked".into())
                }
            }
        }
        let output = observed_child
            .output
            .as_ref()
            .map(|out| String::from_utf8_lossy(&out.stdout).into_owned())
            .unwrap_or_default();
        let errors = observed_child
            .output
            .as_ref()
            .map(|out| String::from_utf8_lossy(&out.stderr).into_owned())
            .unwrap_or_default();
        let trace = calls.lock().unwrap().clone();
        let manifest_count = diagnostic_manifest
            .as_ref()
            .unwrap()
            .requests
            .load(Ordering::SeqCst);
        let authority_absent = !dirs.root.join("headless-policy/client-1").exists();
        let receipt_present = dirs
            .root
            .join("headless-policy/client-1/preparation.json")
            .exists();
        let lock_absent =
            case.ends_with("-missing") && !dirs.root.join("headless-policy/client-1.lock").exists();
        let fixture_path = tmp.path().to_owned();
        let manifest_port = diagnostic_manifest.as_ref().unwrap().port;
        let manifest_join = diagnostic_manifest.as_mut().unwrap().stop_and_join();
        drop(diagnostic_manifest);
        drop(diagnostic_db);
        drop(tmp);
        let fixture_removed = !fixture_path.exists();
        let manifest_closed = std::net::TcpStream::connect(("127.0.0.1", manifest_port)).is_err();
        if persistent_case {
            let docker_closed = std::os::unix::net::UnixStream::connect(&socket).is_err();
            let live = containment
                .as_ref()
                .and_then(|c| c.as_ref().ok())
                .map(ContainedChild::live);
            // Catch even a sensitivity failure: independent recovery and every
            // join must complete before the fixture is allowed to unwind.
            let state_check = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                assert!(
                    matches!(authenticated_live, Some(Ok(true))),
                    "pidfd setup/liveness failed"
                );
                assert!(
                    matches!(live, Some(Ok(true))),
                    "controlled child not live at helper deadline"
                );
                assert!(!observed_child.reaped && observed_child.output.is_none());
                assert!(observed_child
                    .unresolved_child
                    .as_ref()
                    .is_some_and(|c| c.0.is_some()));
                assert_eq!(
                    observed_child
                        .unresolved_child
                        .as_ref()
                        .unwrap()
                        .0
                        .as_ref()
                        .unwrap()
                        .id(),
                    containment.as_ref().unwrap().as_ref().unwrap().child_id
                );
                assert!(
                    !observed_child.signal_attempted && !observed_child.signal_on_error_probe,
                    "persistent helper invoked intercepted signal"
                );
                assert!(observed_child.cleanup_deadline_expired);
                assert!(
                    observed_child.reap_probe_errors > 1,
                    "persistent helper did not repeat error probes"
                );
                assert_eq!(observed_child.errors.len(), 4);
                assert!(
                    observed_child.errors[0].starts_with("owned child escalation probe: ")
                        && observed_child.errors[0].contains("os error 10")
                );
                assert!(
                    observed_child.errors[1].starts_with("owned child reap probe failures (")
                        && observed_child.errors[1].contains("os error 10")
                );
                assert!(observed_child.errors[2].ends_with("not reaped after bounded cleanup"));
                assert_eq!(
                    observed_child.errors[3],
                    "child output pipes did not close within bounded wait"
                );
            }));
            println!("persistent before recovery: authenticated_live={authenticated_live:?} live={live:?} helper_reaped={} retained={} output_absent={} probe_errors={} deadline_expired={} intercepted_signal={} errors={:?} release=true docker_joined={} docker_closed={docker_closed} manifest_joined={} manifest_closed={manifest_closed} fixture_removed={fixture_removed}", observed_child.reaped, observed_child.unresolved_child.as_ref().is_some_and(|c| c.0.is_some()), observed_child.output.is_none(), observed_child.reap_probe_errors, observed_child.cleanup_deadline_expired, observed_child.signal_attempted, observed_child.errors, docker_join.is_ok(), manifest_join.is_ok());
            let recovery = match containment.as_mut() {
                Some(Ok(owner)) => owner.reap(),
                Some(Err(error)) => Err(std::io::Error::other(format!(
                    "containment unavailable: {error}"
                ))),
                None => Err(std::io::Error::other("containment absent")),
            };
            if recovery.is_ok() {
                // Retire only the recovered handle, not the historical helper
                // observation. Never silently transfer it to static retention.
                if let Some(retained) = observed_child.unresolved_child.as_mut() {
                    drop(retained.0.take());
                }
            }
            println!("persistent independent_reap={recovery:?} helper_reaped_after_recovery={} retained_after_recovery={} owner_thread_spawned=false", observed_child.reaped, observed_child.unresolved_child.as_ref().is_some_and(|c| c.0.is_some()));
            drop(containment);
            assert!(recovery.is_ok(), "independent cleanup failed: {recovery:?}");
            assert!(
                state_check.is_ok(),
                "persistent helper state oracle failed before recovery"
            );
            assert!(
                docker_join.is_ok()
                    && docker_closed
                    && manifest_join.is_ok()
                    && manifest_closed
                    && fixture_removed
            );
            assert!(barrier_observation.is_ok());
            assert_eq!(trace.iter().filter(|s| s.contains("/json")).count(), 2);
            assert_eq!(manifest_count, 1);
            println!("persistent cleanup complete before intended assertion");
            panic!("INTENDED persistent helper unresolved after fixture teardown");
        }
        println!("diagnostic case={case} child_exit={:?} child_reaped={} unresolved_child_retained={} signal_attempted={} signal_on_error_probe={} late_notification={} wait_errors={:?} docker_joined={} manifest_joined={} manifest_closed={manifest_closed} trace={trace:?} manifest={manifest_count} stdout={output:?} stderr={errors:?} fixture_removed={fixture_removed}", observed_child.output.as_ref().map(|out| out.status), observed_child.reaped, observed_child.unresolved_child.is_some(), observed_child.signal_attempted, observed_child.signal_on_error_probe, observed_child.late_notification, observed_child.errors, docker_join.is_ok(), manifest_join.is_ok());
        assert!(docker_join.is_ok(), "Docker fixture thread panicked");
        assert!(manifest_join.is_ok(), "manifest fixture thread panicked");
        assert!(manifest_closed, "manifest fixture still listening");
        assert!(fixture_removed, "owned fixture still exists");
        if case.ends_with("-output-failure") || case.ends_with("-wait-failure") {
            assert!(observed_child.reaped);
            let expected = if case.ends_with("-output-failure") {
                "child output read: controlled output read failure"
            } else {
                "owned child escalation probe: "
            };
            if case.ends_with("-wait-failure") {
                assert_eq!(observed_child.errors.len(), 1);
                assert!(observed_child.errors[0].starts_with(expected));
                assert!(observed_child.errors[0].contains("os error 10"));
                assert!(
                    !observed_child.signal_on_error_probe,
                    "signaled on ECHILD-shaped escalation error"
                );
            } else {
                assert_eq!(observed_child.errors, [expected]);
            }
            if case.ends_with("-output-failure") {
                assert!(!observed_child.signal_attempted);
                assert!(observed_child
                    .output
                    .as_ref()
                    .is_some_and(|o| o.status.success()));
            }
            assert_eq!(trace.iter().filter(|s| s.contains("/json")).count(), 2);
            assert_eq!(manifest_count, 1);
            println!("child-error control: {expected}; child reaped; both servers joined and fixture removed before assertion");
            return;
        }
        assert!(
            observed_child.reaped && observed_child.errors.is_empty(),
            "child wait/output failed: {:?}",
            observed_child.errors
        );
        assert!(
            !observed_child.signal_attempted,
            "diagnostic child exceeded bounded wait"
        );
        if late_case {
            assert!(
                observed_child.late_notification,
                "reap-before-notification seam not reached"
            );
            assert_eq!(trace.iter().filter(|s| s.contains("/json")).count(), 2);
            assert_eq!(manifest_count, 1);
            assert!(observed_child
                .output
                .as_ref()
                .is_some_and(|o| o.status.success()));
            println!("late-result control: reaped before notification timeout; no signal; both servers joined and fixture removed");
            return;
        }
        let out = observed_child
            .output
            .expect("reaped child had no output status");
        if case.ends_with("-actor-failure") {
            assert!(
                barrier_observation
                    .as_ref()
                    .is_err_and(|error| error.contains("No such file or directory")),
                "controlled actor read did not fail at held response: {barrier_observation:?}"
            );
            assert_eq!(trace.iter().filter(|s| s.contains("/json")).count(), 2);
            assert_eq!(manifest_count, 1);
            assert!(out.status.success(), "inner diagnostic: {output}\n{errors}");
            println!("controlled actor observation failed before release; exact child reaped; both fixture servers joined; owned fixture removed");
            return;
        }
        assert!(
            barrier_observation.is_ok(),
            "{}",
            barrier_observation.unwrap_err()
        );
        assert_eq!(
            trace
                .iter()
                .filter(|s| s.as_str() == "GET /containers/fika-headless-1/json HTTP/1.1")
                .count(),
            if diagnostic_running { 2 } else { 3 }
        );
        assert_eq!(
            trace
                .iter()
                .filter(|s| s.as_str() == "GET /containers/diagnostic-spt/json HTTP/1.1")
                .count(),
            if diagnostic_full { 2 } else { 0 }
        );
        assert!(
            trace
                .iter()
                .all(|s| s == "GET /containers/fika-headless-1/json HTTP/1.1"
                    || (diagnostic_full && s == "GET /containers/diagnostic-spt/json HTTP/1.1")),
            "lifecycle mutation: {trace:?}"
        );
        assert_eq!(manifest_count, if diagnostic_full { 2 } else { 1 });
        assert!(out.status.success(), "inner diagnostic: {output}\n{errors}");
        assert_eq!(receipt_present, !case.ends_with("-missing"));
        assert!(!fixture_path.exists());
        if case.ends_with("-missing") {
            assert!(
                authority_absent && lock_absent,
                "diagnostic adopted missing policy authority"
            );
        }
        if diagnostic_injection == "stable" {
            let start = output
                .find("{\n  \"completed\"")
                .expect("serialized report absent");
            let end = output[start..].find("\n}").unwrap() + start + 2;
            let report: serde_json::Value = serde_json::from_str(&output[start..end]).unwrap();
            assert_eq!(
                report["pending"],
                if case.ends_with("-missing") { 3 } else { 0 }
            );
            assert_eq!(
                report["completed"],
                if case.ends_with("-missing") { 1 } else { 4 }
            );
            assert_eq!(
                report["cached"],
                if case.contains("-cached-") && !case.ends_with("-missing") {
                    4
                } else {
                    0
                }
            );
            assert_eq!(report["conflicting"], serde_json::json!([]));
        } else {
            assert!(
                !output.contains("\"pending\""),
                "stale success report: {output}"
            );
            assert!(output.contains("diagnostic-refusal: headless context changed"));
        }
        return;
    }
    drop(diagnostic_db);
    if publication {
        let output = observed_child
            .output
            .as_ref()
            .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
            .unwrap_or_default();
        let errors = observed_child
            .output
            .as_ref()
            .map(|o| String::from_utf8_lossy(&o.stderr).into_owned())
            .unwrap_or_default();
        let trace = calls.lock().unwrap().clone();
        let fixture_path = tmp.path().to_owned();
        drop(tmp);
        let removed = !fixture_path.exists();
        println!("publication case={case} child_reaped={} signal_attempted={} wait_errors={:?} docker_joined={} fixture_removed={removed} trace={trace:?}\nINNER STDOUT BEGIN\n{output}\nINNER STDOUT END\nINNER STDERR BEGIN\n{errors}\nINNER STDERR END",observed_child.reaped,observed_child.signal_attempted,observed_child.errors,docker_join.is_ok());
        assert!(
            docker_join.is_ok()
                && removed
                && observed_child.reaped
                && observed_child.errors.is_empty()
                && !observed_child.signal_attempted
        );
        if case.starts_with("descriptor-") {
            let status = observed_child.output.as_ref().and_then(|o| o.status.code());
            let appearance = case == "descriptor-missing-runtime-upper-control"
                || case == "descriptor-runtime-upper-appears-mid-copy-refusal";
            let witness = if appearance {
                "APPEARANCE"
            } else {
                "DESCRIPTOR"
            };
            assert!(output.contains(&format!("{witness}_WITNESS id={case} ")));
            assert!(output.contains(&format!(
                "{witness}_HTTPS_CLEANUP id={case} joined=true closed=true"
            )));
            println!("DESCRIPTOR_CHILD id={case} exit={status:?} reaped=true docker_joined=true fixture_removed=true");
            if case == "descriptor-mid-copy-runtime-upper-refusal" && status == Some(101) {
                assert!(
                    errors.contains(
                        "publication root generation replacement escaped the in-flight copy"
                    ),
                    "wrong descriptor child failure: {errors}"
                );
                assert!(output.contains(
                    "DESCRIPTOR_REPLACEMENT id=descriptor-mid-copy-runtime-upper-refusal "
                ));
                assert_eq!(
                    trace.iter().filter(|line| line.contains("/start")).count(),
                    1,
                    "wrong observed start count for descriptor RED: {trace:?}"
                );
                panic!("publication root generation replacement escaped the in-flight copy");
            }
            if case == "descriptor-runtime-upper-appears-mid-copy-refusal" && status == Some(101) {
                assert!(
                    errors
                        .contains("higher publication root appearance escaped the in-flight copy"),
                    "wrong appearance child failure: {errors}"
                );
                assert!(output.contains(
                    "APPEARANCE_CREATED id=descriptor-runtime-upper-appears-mid-copy-refusal "
                ));
                assert_eq!(
                    trace.iter().filter(|line| line.contains("/start")).count(),
                    1,
                    "wrong observed start count for appearance RED: {trace:?}"
                );
                panic!("higher publication root appearance escaped the in-flight copy");
            }
            publication::namespace::assert_descriptor_trace(case, &trace);
            assert_eq!(status, Some(0), "descriptor child failed: {errors}");
            return;
        }
        assert!(
            observed_child
                .output
                .as_ref()
                .is_some_and(|o| o.status.success()),
            "inner publication failure: {errors}"
        );
        if case == "diagnostic-publication-startup-shrink" {
            assert_eq!(
                trace
                    .iter()
                    .filter(|s| s.contains("/fika-headless-1/wait"))
                    .count(),
                1
            );
            assert_eq!(
                trace
                    .iter()
                    .filter(|s| s.contains("/fika-headless-2/wait"))
                    .count(),
                2
            );
            assert!(!trace
                .iter()
                .any(|s| s.contains("/start") || s.contains("/stop")));
            assert!(output.contains("SHRINK_OWNERS_OBSERVED"));
        } else if case.starts_with("diagnostic-publication-startup-deferred-") {
            assert!(output.contains("DEFERRED_OWNER_RETIRED"));
            assert!(!trace.iter().any(|s| s.contains("/start")));
            assert_eq!(
                trace.iter().filter(|s| s.contains("/stop")).count(),
                usize::from(case.ends_with("-stop"))
            );
        } else if case.starts_with("diagnostic-publication-startup-prestart-") {
            assert!(output.contains("PRESTART_RECHECK_OBSERVED"));
            assert!(!trace.iter().any(|s| s.contains("/start")));
        } else if case == "diagnostic-publication-startup-cancel-owner" {
            assert!(!trace.iter().any(|s| s.contains("/start")));
            assert!(output.contains("CANCEL_OWNER_OBSERVED"));
        } else if case == "diagnostic-publication-startup-env-manual" {
            assert!(trace.iter().all(|s| s.contains("/json")));
            assert!(output.contains("MANUAL_POLICY_OBSERVED"));
        } else if case == "diagnostic-publication-startup-scale-zero" {
            assert!(trace
                .iter()
                .all(|s| !s.contains("/start") && !s.contains("/wait")));
            assert!(output.contains("INFLIGHT_SCALE_OBSERVED"));
        } else if case == "diagnostic-publication-startup-stale" {
            assert!(!trace.iter().any(|s| s.contains("/start")));
            assert!(output.contains("STALE_TICK_OBSERVED"));
        } else if case == "diagnostic-publication-startup-fail-budget" {
            assert!(!trace.iter().any(|s| s.contains("/start")));
            assert!(output.contains("STARTUP_BUDGET_OBSERVED"));
        } else if case == "diagnostic-publication-startup-auto"
            || case == "diagnostic-publication-startup-manual-stop"
            || case == "diagnostic-publication-startup-clean-exit"
            || case == "diagnostic-publication-startup-unknown"
            || case == "diagnostic-publication-startup-policy-reload"
            || case == "diagnostic-publication-startup-converging-exit"
            || case == "diagnostic-publication-startup-prep-converge"
            || case == "diagnostic-publication-startup-competing"
            || case.starts_with("diagnostic-publication-startup-busy-")
        {
            assert_eq!(
                trace.iter().filter(|s| s.contains("/stop")).count(),
                usize::from(case.ends_with("manual-stop"))
            );
            assert_eq!(
                trace.iter().filter(|s| s.contains("/start")).count(),
                if case.ends_with("clean-exit") { 2 } else { 1 }
            );
            assert!(output.contains("STARTUP_AUTO_OBSERVED"));
        } else if case.starts_with("diagnostic-publication-owned-") {
            publication::assert_owned_trace(case, &trace);
        } else if cold {
            publication::cold::assert_child(case, &output, &trace);
        } else if case.starts_with("diagnostic-publication-ownership-") {
            publication::ownership::assert_child(case, &output, &trace);
        } else if case.starts_with("diagnostic-publication-namespace-") {
            let id = case
                .strip_prefix("diagnostic-publication-namespace-")
                .unwrap();
            let witness = format!("NAMESPACE_WITNESS id={id} ");
            assert_eq!(
                output.matches(&witness).count(),
                1,
                "namespace child witness absent"
            );
            assert!(output.contains(&format!(
                "NAMESPACE_HTTPS_CLEANUP id={id} joined=true closed=true"
            )));
            publication::namespace::assert_trace(id, &trace);
            println!("NAMESPACE_CHILD_COMPLETE id={id} exit=0 reaped=true docker_joined=true fixture_removed=true");
        } else if case.starts_with("diagnostic-publication-filtered-") {
            let spec = publication::filtered::expected(case).expect("unknown filtered child ID");
            publication::filtered::assert_trace(spec, &trace);
            let witness = format!("FILTERED_WITNESS id={} stage={} baseline_https=1 baseline_start=1 intentional_stop=1 second_https=1 served_sha256={} served_size={} second_outcome={}",
                spec.id, spec.stage, spec.sha256, spec.size, if spec.stage == "control" { "start" } else { "refusal" });
            assert_eq!(output.matches("FILTERED_WITNESS id=").count(), 1);
            assert!(
                output.contains(&witness) && output.contains("state_preserved=true"),
                "matching filtered child witness absent: {witness}"
            );
            assert_eq!(
                output.matches("FILTERED_ERROR id=").count(),
                usize::from(spec.stage != "control")
            );
            assert!(
                output.contains(&format!(
                    "FILTERED_HTTPS_CLEANUP id={} joined=true closed=true",
                    spec.id
                )),
                "HTTPS cleanup absent"
            );
            println!("FILTERED_CHILD_COMPLETE id={} exit=0 reaped=true docker_joined=true fixture_removed=true", spec.id);
        } else if let Some(spec) = publication::manifest::expected(case) {
            publication::manifest::assert_trace(spec, &trace);
            let witness = format!("MANIFEST_WITNESS id={} stage={} baseline_https=1 baseline_start=1 intentional_stop=1 second_https=1 served_sha256={} served_size={} second_outcome={}",
                spec.id, spec.stage, spec.sha256, spec.size, if spec.stage == "control" { "start" } else { "refusal" });
            assert_eq!(
                output.matches("MANIFEST_WITNESS id=").count(),
                1,
                "child must execute exactly one case"
            );
            assert!(
                output.contains(&witness) && output.contains("state_preserved=true"),
                "matching child witness absent: {witness}"
            );
            assert_eq!(
                output.matches("MANIFEST_ERROR id=").count(),
                usize::from(spec.stage != "control")
            );
            assert!(
                output.contains(&format!(
                    "MANIFEST_HTTPS_CLEANUP id={} joined=true closed=true",
                    spec.id
                )),
                "HTTPS cleanup witness absent"
            );
            println!("MANIFEST_CHILD_COMPLETE id={} exit=0 reaped=true docker_joined=true fixture_removed=true", spec.id);
        } else {
            publication::assert_trace(case, &trace);
        }
        return;
    }
    assert!(docker_join.is_ok(), "Docker fixture thread panicked");
    assert!(
        observed_child.reaped && observed_child.errors.is_empty(),
        "child wait/output failed: {:?}",
        observed_child.errors
    );
    let out = observed_child
        .output
        .expect("reaped child had no output status");
    assert!(
        out.status.success(),
        "{case}: {}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    if case == "tick-running" {
        let output = String::from_utf8_lossy(&out.stdout);
        let json = &output[output.find('{').expect("CLI report absent")
            ..=output.rfind('}').expect("CLI report incomplete")];
        let report: serde_json::Value = serde_json::from_str(json).unwrap();
        assert_eq!(report["pending"], 4, "CLI did not serialize pending work");
    }
    if case.starts_with("tick-") || case.starts_with("guard-") {
        print!("{}", String::from_utf8_lossy(&out.stdout));
    }
    let calls = calls.lock().unwrap();
    if case.starts_with("generation-") {
        assert!(
            calls.iter().any(|s| s.starts_with("DELETE ")),
            "must exercise container teardown"
        );
        assert_eq!(
            calls.iter().filter(|s| s.contains("/start")).count(),
            1,
            "replacement starts exactly once"
        );
    }
    if case == "boot-policy-change" {
        assert_eq!(calls.iter().filter(|s| s.contains("/start")).count(), 1);
        assert!(calls.iter().any(|s| s.contains("/stop")));
    }
    if [
        "valid",
        "native",
        "preconfigured",
        "memory",
        "graceful-valid",
        "payload-cold",
    ]
    .contains(&case)
    {
        let expected = if case == "valid" || case == "native" {
            2
        } else {
            1
        };
        assert_eq!(
            calls.iter().filter(|s| s.contains("/start")).count(),
            expected,
            "successful orchestration omitted a start: {calls:?}"
        );
    }
    if case.starts_with("busy-") {
        assert!(
            calls.is_empty(),
            "busy operation made external calls: {calls:?}"
        );
    }
    if case == "tick-running" {
        assert!(
            calls.iter().filter(|s| s.contains("/json")).count() >= 3,
            "no live container observations: {calls:?}"
        );
        assert!(
            !calls
                .iter()
                .any(|s| ["/start", "/stop", "/create?", "DELETE "]
                    .iter()
                    .any(|action| s.contains(action))),
            "running observation changed lifecycle: {calls:?}"
        );
        println!("tick-running docker requests: {calls:?}");
    }
    if case == "tick-create" {
        assert!(
            calls.iter().any(|s| s.contains("/create?")),
            "positive control skipped creation: {calls:?}"
        );
        assert_eq!(calls.iter().filter(|s| s.contains("/start")).count(), 1);
        println!("tick-create docker requests: {calls:?}");
    }
    if case.starts_with("guard-") {
        assert_eq!(
            calls.iter().filter(|s| s.contains("/start")).count(),
            1,
            "uncancelled control must start exactly once: {calls:?}"
        );
        assert!(
            !calls
                .iter()
                .any(|s| s.contains("/stop") || s.starts_with("DELETE ") || s.contains("/create?")),
            "unexpected lifecycle request: {calls:?}"
        );
        println!("guard-copy docker requests: {calls:?}");
    }
    if [
        "invalid",
        "clean",
        "crash",
        "wrong-id",
        "backing-replace",
        "cancel",
        "memory-invalid",
        "memory-raid",
        "memory-manual",
        "graceful-invalid",
        "graceful-raid",
        "graceful-manual",
    ]
    .contains(&case)
    {
        assert!(
            !calls.iter().any(|s| s.contains("/start")),
            "failed preparation started: {calls:?}"
        );
    }
    if case.starts_with("tick-") || case.starts_with("guard-") {
        let owned_root = tmp.path().to_owned();
        drop(calls);
        drop(tmp);
        assert!(!owned_root.exists(), "owned fixture cleanup failed");
        println!("{case} fixture={} removed=true", owned_root.display());
    }
}

/// Compare path shape, mode and bytes; atime is deliberately excluded.
fn diagnostic_snapshot(root: &std::path::Path) -> BTreeMap<PathBuf, (u32, Vec<u8>)> {
    use std::os::unix::fs::PermissionsExt;
    fn walk(
        root: &std::path::Path,
        dir: &std::path::Path,
        out: &mut BTreeMap<PathBuf, (u32, Vec<u8>)>,
    ) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let p = entry.unwrap().path();
            let m = std::fs::symlink_metadata(&p).unwrap();
            if p.file_name().unwrap() == "docker.sock"
                || p.file_name().unwrap() == "quartermaster.db-shm"
            {
                continue;
            }
            out.insert(
                p.strip_prefix(root).unwrap().to_owned(),
                (
                    m.permissions().mode(),
                    if m.is_file() {
                        std::fs::read(&p).unwrap()
                    } else {
                        Vec::new()
                    },
                ),
            );
            if m.is_dir() {
                walk(root, &p, out);
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(root, root, &mut out);
    let dirs = QumaDirs::from_root(root.to_owned());
    out.insert(
        PathBuf::from("__parsed_generation_and_proofs__"),
        (
            0,
            super::reconcile::diagnostic_generation(&dirs, 1).unwrap(),
        ),
    );
    out
}
