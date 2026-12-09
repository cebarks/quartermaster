use super::*;
use std::{
    io::{BufRead, BufReader},
    process::{Child, Stdio},
    sync::mpsc,
    time::{Duration, Instant},
};

struct HeldDaemon(Child);
impl HeldDaemon {
    fn start(upper: &Path) -> Self {
        let mut child = Command::new("sh")
            .args([
                "-c",
                "printf 'ready\\n'; read -r release; exit 0",
                "fuse-overlayfs",
            ])
            .arg(format!("upperdir={}", upper.display()))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let mut ready = String::new();
        BufReader::new(child.stdout.take().unwrap())
            .read_line(&mut ready)
            .unwrap();
        let actor = Self(child);
        assert_eq!(ready, "ready\n");
        actor
    }
    fn finish(&mut self) -> std::io::Result<std::process::ExitStatus> {
        drop(self.0.stdin.take());
        self.0.wait()
    }
}
impl Drop for HeldDaemon {
    fn drop(&mut self) {
        let _ = self.finish();
    }
}

fn mounted(path: &Path) -> bool {
    std::fs::read_to_string("/proc/self/mountinfo")
        .unwrap()
        .lines()
        .any(|line| line.split_whitespace().nth(4) == path.to_str())
}

#[test]
fn unmount_waits_for_daemon_quiescence_before_cleanup() {
    let f = Fixture::new(false, true);
    let state = f.dirs.root.join("native-teardown");
    create_private_state(&state);
    let mut view = Mounted::new(&f.dirs, 1, &state).unwrap();
    let path = view.path.clone();
    let work = view.temp.as_ref().unwrap().path().to_owned();
    let mut actor = HeldDaemon::start(&f.dirs.headless_upper(1));
    let (send, recv) = mpsc::channel();
    let worker = std::thread::spawn(move || {
        let result = view.unmount();
        drop(view);
        send.send(result).unwrap();
    });
    let deadline = Instant::now() + Duration::from_secs(5);
    while mounted(&path) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(2));
    }
    let detached = !mounted(&path);
    let early = recv.recv_timeout(Duration::from_millis(250));
    let retained_while_live = work.exists();
    let still_live = actor.0.try_wait().unwrap().is_none();
    let actor_result = actor.finish();
    let (premature, completion) = match early {
        Ok(result) => (true, result),
        Err(mpsc::RecvTimeoutError::Timeout) => {
            (false, recv.recv_timeout(Duration::from_secs(10)).unwrap())
        }
        Err(error) => panic!("unmount worker disconnected: {error}"),
    };
    let joined = worker.join();
    assert!(actor_result.unwrap().success());
    assert!(joined.is_ok());
    assert!(detached, "the actual native mount did not detach");
    assert!(still_live, "controlled actor exited before release");
    assert!(
        !premature,
        "native unmount returned while a backing daemon was still live"
    );
    assert!(
        retained_while_live,
        "native work was removed before daemon quiescence"
    );
    completion.unwrap();
    assert!(!work.exists(), "quiescent native work was not cleaned up");
}

#[test]
fn unmount_timeout_retains_work_and_live_daemon_refusal() {
    let f = Fixture::new(false, true);
    let state = f.dirs.root.join("native-timeout");
    create_private_state(&state);
    let mut view = Mounted::new(&f.dirs, 1, &state).unwrap();
    let path = view.path.clone();
    let work = view.temp.as_ref().unwrap().path().to_owned();
    let mut actor = HeldDaemon::start(&f.dirs.headless_upper(1));
    let result = view.unmount();
    drop(view);
    let detached = !mounted(&path);
    let retained = work.exists();
    let refused = refuse_busy(&f.dirs, 1).map_err(|error| format!("{error:#}"));
    let live = actor.0.try_wait().unwrap().is_none();
    let reaped = actor.finish();
    assert!(reaped.unwrap().success());
    assert!(detached);
    assert!(live);
    assert!(refused.unwrap_err().contains("active FUSE daemon"));
    let error = result.expect_err("unmount must refuse while daemon quiescence is unproven");
    assert!(format!("{error:#}").contains("daemon"));
    assert!(retained, "unproven daemon exit must retain native work");
}
