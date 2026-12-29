//! Real private Podman storage + service, real native FUSE; no existing client.
#![allow(clippy::unwrap_used)]
use crate::{
    container::{ContainerManager, CreateContainerOpts, OverlayMount, SelinuxLabel, VolumeMount},
    dirs::QumaDirs,
};
use anyhow::{bail, Context, Result};
use std::{
    fs::{File, OpenOptions},
    io::{Read, Write},
    path::{Path, PathBuf},
    process::{Child, Command, ExitStatus, Stdio},
    sync::Arc,
    time::{Duration, Instant},
};

const REAP_RESERVE: Duration = Duration::from_secs(2);
const SYNTHETIC_OPERATION: Duration = Duration::from_secs(2);

// A retained direct handle is the only synthetic signal authority. Drop never
// blocks on unwind; callers must explicitly finish and verify reaping.
struct OwnedChild {
    child: Child,
    reaped: bool,
}

impl OwnedChild {
    fn new(child: Child) -> Self {
        Self {
            child,
            reaped: false,
        }
    }

    fn until(&mut self, deadline: Instant) -> Result<Option<ExitStatus>> {
        loop {
            if let Some(status) = self.child.try_wait()? {
                self.reaped = true;
                return Ok(Some(status));
            }
            if Instant::now() >= deadline {
                return Ok(None);
            }
            std::thread::sleep(
                Duration::from_millis(10).min(deadline.saturating_duration_since(Instant::now())),
            );
        }
    }

    fn terminate_and_reap(&mut self) -> Result<ExitStatus> {
        if let Some(status) = self.child.try_wait()? {
            self.reaped = true;
            return Ok(status);
        }
        self.child.kill().context("terminate owned direct child")?;
        self.until(Instant::now() + REAP_RESERVE)?
            .context("owned direct child not reaped within reserve")
    }
}

impl Drop for OwnedChild {
    fn drop(&mut self) {
        if !self.reaped {
            let _ = self.child.kill(); // best effort only; NEVER cleanup proof
        }
    }
}

struct Service(OwnedChild);
impl Service {
    fn shutdown(&mut self) -> Result<ExitStatus> {
        self.0.terminate_and_reap()
    }

    fn shutdown_recorded_until(
        &mut self,
        deadline: Instant,
        observation: &mut ShutdownObservation,
    ) -> Result<ExitStatus> {
        observation.entered += 1;
        let result: Result<ExitStatus> = (|| {
            anyhow::ensure!(
                Instant::now() < deadline,
                "provider cleanup deadline exhausted"
            );
            if let Some(status) = self.0.child.try_wait()? {
                self.0.reaped = true;
                return Ok(status);
            }
            self.0
                .child
                .kill()
                .context("terminate owned direct provider")?;
            self.0
                .until(deadline.min(Instant::now() + REAP_RESERVE))?
                .context("owned direct provider reap unproven")
        })();
        observation.returned += 1;
        observation.reaped = self.0.reaped;
        match &result {
            Ok(status) => {
                observation.successful += 1;
                observation.status = Some(*status);
            }
            Err(error) => observation.error = Some(format!("{error:#}")),
        }
        result
    }
}

struct CommandOutcome {
    status: ExitStatus,
    stdout: PathBuf,
    stderr: PathBuf,
    timed_out: bool,
    reaped: bool,
}

fn capture_file(path: &Path) -> Result<File> {
    Ok(OpenOptions::new().write(true).create_new(true).open(path)?)
}

fn bounded_excerpt(path: &Path) -> Result<String> {
    let mut bytes = Vec::new();
    File::open(path)?.take(4096).read_to_end(&mut bytes)?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

fn run_owned_command(
    mut command: Command,
    deadline: Instant,
    capture: &Path,
) -> Result<CommandOutcome> {
    let stdout = capture.join("stdout");
    let stderr = capture.join("stderr");
    let raw_context = || format!("stdout={} stderr={}", stdout.display(), stderr.display());
    command.stdout(Stdio::from(
        capture_file(&stdout).with_context(raw_context)?,
    ));
    command.stderr(Stdio::from(
        capture_file(&stderr).with_context(raw_context)?,
    ));
    let mut owned = OwnedChild::new(
        command
            .spawn()
            .context("spawn owned command")
            .with_context(raw_context)?,
    );
    let done = owned.until(deadline);
    let (status, timed_out) = match done {
        Ok(Some(status)) => (status, false),
        Ok(None) => (
            owned.terminate_and_reap().with_context(|| {
                format!(
                    "direct-child reap unproven; stdout={} stderr={}",
                    stdout.display(),
                    stderr.display()
                )
            })?,
            true,
        ),
        Err(error) => {
            let cleanup = owned.terminate_and_reap();
            bail!(
                "wait failed: {error:#}; direct-child cleanup: {cleanup:?}; stdout={} stderr={}",
                stdout.display(),
                stderr.display()
            );
        }
    };
    Ok(CommandOutcome {
        status,
        stdout,
        stderr,
        timed_out,
        reaped: owned.reaped,
    })
}

fn require_success(out: &CommandOutcome, phase: &str) -> Result<()> {
    if out.timed_out || !out.status.success() || !out.reaped {
        let stdout = bounded_excerpt(&out.stdout);
        let stderr = bounded_excerpt(&out.stderr);
        bail!(
            "{phase}: status={:?} timed_out={} reaped={} stdout_path={} stderr_path={} stdout={stdout:?} stderr={stderr:?}",
            out.status,
            out.timed_out,
            out.reaped,
            out.stdout.display(),
            out.stderr.display()
        );
    }
    Ok(())
}

async fn until_async<T>(
    deadline: Instant,
    phase: &str,
    future: impl std::future::Future<Output = Result<T>>,
) -> Result<T> {
    tokio::time::timeout_at(tokio::time::Instant::from_std(deadline), future)
        .await
        .with_context(|| format!("{phase} elapsed deadline"))?
}

fn terminal_observation(
    status: Option<&str>,
    exit_code: Option<i64>,
    observation: &Path,
) -> anyhow::Result<bool> {
    match status {
        Some("exited") => {
            anyhow::ensure!(exit_code == Some(0), "observer exit: {exit_code:?}");
            anyhow::ensure!(
                std::fs::read(observation)? == b"entered\ncomplete\n",
                "observer did not commit exact complete marker"
            );
            Ok(true)
        }
        Some("dead") => anyhow::bail!("observer container died"),
        _ => Ok(false),
    }
}

async fn observe_terminal(
    manager: &ContainerManager,
    name: &str,
    observation: &Path,
    deadline: Instant,
) -> anyhow::Result<()> {
    loop {
        let info = until_async(deadline, "observer inspect", manager.inspect(name)).await?;
        let state = info
            .state
            .ok_or_else(|| anyhow::anyhow!("missing native state"))?;
        if terminal_observation(
            state.status.as_ref().map(AsRef::as_ref),
            state.exit_code,
            observation,
        )? {
            return Ok(());
        }
        if Instant::now() >= deadline {
            anyhow::bail!("observer did not reach terminal state within native deadline");
        }
        tokio::time::sleep(
            std::time::Duration::from_millis(20)
                .min(deadline.saturating_duration_since(Instant::now())),
        )
        .await;
    }
}

#[test]
fn observer_requires_terminal_zero_and_exact_complete_marker() {
    let tmp = tempfile::tempdir().unwrap();
    let observation = tmp.path().join("observation");
    std::fs::write(&observation, b"entered\n").unwrap();
    assert!(
        observation.is_file(),
        "old existence oracle would accept this"
    );
    assert!(!terminal_observation(Some("running"), None, &observation).unwrap());
    assert!(terminal_observation(Some("exited"), Some(0), &observation).is_err());
    std::fs::write(&observation, b"entered\nincomplete\n").unwrap();
    assert!(terminal_observation(Some("exited"), Some(3), &observation).is_err());
    std::fs::write(&observation, b"entered\ncomplete\n").unwrap();
    assert!(!terminal_observation(Some("running"), None, &observation).unwrap());
    assert!(terminal_observation(Some("exited"), Some(3), &observation).is_err());
    assert!(terminal_observation(Some("dead"), None, &observation).is_err());
    assert!(terminal_observation(Some("exited"), Some(0), &observation).unwrap());
}

#[path = "native_owned.rs"]
mod native_owned;

#[test]
fn native_never_started_creation_prepares_without_boot_or_relaxed_existing_inspection() {
    native_owned::launch();
}

#[test]
fn native_created_preparation_refusal_rolls_back_original_before_cleanup() {
    native_owned::launch_refusal();
}

// Synthetic refusal/report controls. A directly owned provider may be stopped
// even when synthetic container cleanup is refused.
#[derive(Debug, PartialEq, Eq)]
enum CleanupEvent {
    ContainerAction(String),
    ProviderStop,
    ProviderReaped,
}

fn cleanup_container_and_provider<P: ProviderAccess>(
    root: &Path,
    case: &str,
    socket_generation: Option<(u64, u64)>,
    child_attempted: bool,
    child_out: Option<&CommandOutcome>,
    service: P,
    failures: &mut Vec<String>,
    action: impl FnOnce(&Path, &str, Option<(u64, u64)>, &str) -> Result<()>,
    mut observe: impl FnMut(CleanupEvent),
) -> bool {
    if child_out.is_some_and(|out| out.reaped) {
        if let Err(error) = created_receipt_id(root, case, socket_generation).and_then(|id| {
            observe(CleanupEvent::ContainerAction(id.clone()));
            action(root, case, socket_generation, &id)
        }) {
            failures.push(format!("container cleanup: {error:#}"));
        }
    } else if child_attempted {
        failures.push("container cleanup refused: recursive child reap unproven".into());
    }
    let mut provider_reaped = false;
    service.with_provider(|slot, observation, deadline| {
        if let Some(owned) = slot.as_mut() {
            observe(CleanupEvent::ProviderStop);
            match owned.shutdown_recorded_until(deadline, observation) {
                Ok(_) => {
                    provider_reaped = owned.0.reaped;
                    if provider_reaped {
                        observe(CleanupEvent::ProviderReaped);
                    }
                }
                Err(error) => failures.push(format!("service shutdown/reap: {error:#}")),
            }
        }
    });
    provider_reaped
}

// The synthetic NH1 controls still exercise the historical receipt independently.
async fn publish_created_receipt(
    manager: &ContainerManager,
    created: &super::runtime::CreatedClient,
    root: &Path,
    socket_generation: (u64, u64),
    case: &str,
) -> Result<bollard::models::ContainerInspectResponse> {
    let container_id = created.created_container_id();
    let mut receipt = capture_file(&root.join("created-container.json"))?;
    serde_json::to_writer(
        &mut receipt,
        &serde_json::json!({
            "id": container_id, "socket_dev": socket_generation.0,
            "socket_ino": socket_generation.1,
            "store": root.join("storage"), "case": case
        }),
    )?;
    receipt.sync_all()?;
    let info = manager.inspect(container_id).await?;
    anyhow::ensure!(
        info.id.as_deref() == Some(container_id),
        "created ID changed; retain fixture"
    );
    let named = manager.inspect("fika-headless-1").await?;
    anyhow::ensure!(
        named.id.as_deref() == Some(container_id),
        "created name identity changed; retain fixture"
    );
    Ok(info)
}

// Only the exclusive post-create receipt can authorize removal. In particular,
// a missing receipt after a possible create does not authorize name lookup/removal.
fn cleanup_created_container(
    root: &Path,
    case: &str,
    socket_generation: Option<(u64, u64)>,
) -> Result<()> {
    let _id = created_receipt_id(root, case, socket_generation)?;
    // Neither this receipt nor a separately created Docker connection proves
    // original peer/guard continuity, child descendants, or the WORK transition.
    // A positive native removal requires a separately reviewed proof supplier.
    bail!("native container cleanup proof unavailable; retain fixture")
}

fn created_receipt_id(
    root: &Path,
    case: &str,
    socket_generation: Option<(u64, u64)>,
) -> Result<String> {
    use std::os::unix::fs::MetadataExt;
    let receipt_path = root.join("created-container.json");
    let receipt_meta = std::fs::symlink_metadata(&receipt_path)
        .context("created ID receipt missing; retain fixture")?;
    anyhow::ensure!(
        receipt_meta.file_type().is_file() && receipt_meta.uid() == unsafe { libc::geteuid() },
        "created ID receipt replaced; retain fixture"
    );
    anyhow::ensure!(
        receipt_meta.len() <= 4096,
        "created ID receipt too large; retain fixture"
    );
    let mut bytes = Vec::new();
    File::open(&receipt_path)?
        .take(4096)
        .read_to_end(&mut bytes)?;
    let receipt: serde_json::Value = serde_json::from_slice(&bytes)?;
    let generation = socket_generation.context("unproven service endpoint")?;
    Ok(require_cleanup_identity(root, case, generation, &receipt)?.to_owned())
}

fn synthetic_command(case: &str) -> Command {
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .args([
            "--exact",
            "headless::exclusions::native_tests::native_harness_direct_success",
            "--nocapture",
        ])
        .env("QUMA_NATIVE_HARNESS_CASE", case);
    command
}

#[test]
fn native_harness_direct_success() {
    if let Ok(case) = std::env::var("QUMA_NATIVE_HARNESS_CASE") {
        match case.as_str() {
            "success" => {
                print!("direct-success\n");
                eprint!("direct-diagnostic\n");
            }
            "finite-delay" => std::thread::sleep(Duration::from_millis(600)),
            "nonzero" => {
                std::io::stdout().write_all(b"entered\ncomplete\n").unwrap();
                std::process::exit(3);
            }
            "pressure" => {
                std::io::stdout().write_all(&vec![b'x'; 65536]).unwrap();
                std::io::stderr().write_all(&vec![b'y'; 65536]).unwrap();
            }
            _ => panic!("unknown synthetic case {case}"),
        }
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let out = run_owned_command(
        synthetic_command("success"),
        Instant::now() + SYNTHETIC_OPERATION,
        tmp.path(),
    )
    .unwrap();
    require_success(&out, "direct success").unwrap();
    assert_eq!(
        std::fs::read(&out.stdout)
            .unwrap()
            .windows(15)
            .filter(|w| *w == b"direct-success\n")
            .count(),
        1
    );
    assert!(bounded_excerpt(&out.stderr)
        .unwrap()
        .contains("direct-diagnostic"));
    println!("NATIVE_HARNESS_CASE id=direct-success reaped=true");
}

#[test]
fn native_harness_finite_stall_deadline() {
    let tmp = tempfile::tempdir().unwrap();
    let out = run_owned_command(
        synthetic_command("finite-delay"),
        Instant::now() + Duration::from_millis(200),
        tmp.path(),
    )
    .unwrap();
    assert!(
        out.timed_out && out.reaped,
        "deadline did not terminate/reap direct child"
    );
    println!("NATIVE_HARNESS_CASE id=finite-stall reaped=true");
}

#[test]
fn native_harness_nonzero_success_marker() {
    let tmp = tempfile::tempdir().unwrap();
    let out = run_owned_command(
        synthetic_command("nonzero"),
        Instant::now() + SYNTHETIC_OPERATION,
        tmp.path(),
    )
    .unwrap();
    assert_eq!(out.status.code(), Some(3));
    assert!(std::fs::read(&out.stdout)
        .unwrap()
        .windows(b"entered\ncomplete\n".len())
        .any(|w| w == b"entered\ncomplete\n"));
    assert!(require_success(&out, "nonzero marker")
        .unwrap_err()
        .to_string()
        .contains("status="));
    assert!(out.reaped && !out.timed_out);
    println!("NATIVE_HARNESS_CASE id=nonzero-marker reaped=true");
}

#[test]
fn native_harness_simultaneous_output_pressure() {
    let tmp = tempfile::tempdir().unwrap();
    let out = run_owned_command(
        synthetic_command("pressure"),
        Instant::now() + SYNTHETIC_OPERATION,
        tmp.path(),
    )
    .unwrap();
    require_success(&out, "simultaneous output").unwrap();
    let mut captures = Vec::new();
    for (file, needle) in [(&out.stdout, b'x'), (&out.stderr, b'y')] {
        let data = std::fs::read(file).unwrap();
        let longest = data
            .split(|&byte| byte != needle)
            .map(<[u8]>::len)
            .max()
            .unwrap_or(0);
        assert_eq!(longest, 65536, "measured contiguous payload changed");
        captures.push(data.len());
    }
    println!("NATIVE_HARNESS_CASE id=output-pressure reaped=true stdout_payload_run=65536 stderr_payload_run=65536 stdout_capture={} stderr_capture={}", captures[0], captures[1]);
}

fn combine_failures(primary: Result<()>, cleanup: Result<()>) -> Result<()> {
    match (primary, cleanup) {
        (Err(a), Err(b)) => bail!("primary: {a:#}; cleanup: {b:#}"),
        (Err(a), _) => Err(a),
        (_, Err(b)) => Err(b),
        _ => Ok(()),
    }
}

#[test]
fn native_harness_partial_setup_readiness() {
    let tmp = tempfile::tempdir().unwrap();
    let mut command = synthetic_command("finite-delay");
    let stdout = tmp.path().join("setup-stdout");
    let stderr = tmp.path().join("setup-stderr");
    command
        .stdout(capture_file(&stdout).unwrap())
        .stderr(capture_file(&stderr).unwrap());
    let mut child = OwnedChild::new(command.spawn().unwrap());
    let ready = tmp.path().join("missing-readiness");
    let deadline = Instant::now() + Duration::from_millis(200);
    let primary = loop {
        if ready.exists() {
            break Ok(());
        }
        if Instant::now() >= deadline {
            break Err(anyhow::anyhow!("readiness elapsed deadline"));
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    let cleanup = child.terminate_and_reap().map(|_| ());
    let error = combine_failures(primary, cleanup).unwrap_err();
    assert!(error.to_string().contains("readiness elapsed deadline") && child.reaped);
    assert!(!ready.exists());
    println!("NATIVE_HARNESS_CASE id=partial-readiness reaped=true");
}

#[test]
fn native_harness_async_observer_stall() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    rt.block_on(async {
        let (sender, receiver) = tokio::sync::oneshot::channel::<()>();
        let provider = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(600)).await;
            let _ = sender.send(());
        });
        let result = until_async(
            Instant::now() + Duration::from_millis(200),
            "observer API",
            async { receiver.await.context("private responder ended") },
        )
        .await;
        provider.abort();
        let joined = provider.await;
        assert!(result.unwrap_err().to_string().contains("elapsed deadline"));
        assert!(joined.unwrap_err().is_cancelled());
    });
    println!("NATIVE_HARNESS_CASE id=async-stall provider_joined=true");
}

#[test]
fn native_harness_primary_and_cleanup_failure() {
    for control in DualControl::ALL {
        let report = synthetic_finalizer_case("dual-failure", control).unwrap();
        assert_fixture_health(&report);
        let error = render_final_report(&report);
        assert!(error.to_string().contains("primary setup error"));
        assert!(error.to_string().contains("cleanup verification error"));
        assert!(
            report
                .failures
                .iter()
                .any(|f| f.phase == FixturePhase::Setup
                    && format!("{:#}", f.error).contains("primary setup error")),
            "primary chain lost from sealed report"
        );
        assert!(
            report
                .failures
                .iter()
                .any(|f| f.phase == FixturePhase::ContainerCleanup
                    && format!("{:#}", f.error).contains("cleanup verification error")),
            "cleanup chain lost from sealed report"
        );
        assert_eq!(report.container.entered_ids.len(), 1);
        assert_eq!(report.container.accepted_ids.len(), 1);
        assert_eq!(report.container.returned_errors.len(), 1);
        assert!(report.container.successful_ids.is_empty());
        assert_eq!(
            (report.root_callback_entry, report.root_callback_completion),
            (0, 0)
        );
        if control == DualControl::Fallback {
            assert_eq!(report.candidate.entered, 0);
            assert_eq!(report.fallback.observation.entered, 1);
            assert!(report.fallback.reaped);
            assert!(error.contains("injected fallback diagnostic"));
            assert!(error.contains("post-operation diagnostic cause"));
        }
    }
    println!("NATIVE_HARNESS_CASE id=dual-failure retained=true");
}

#[test]
fn native_harness_legacy_publication_deadline_diverges_saved_and_asserted_state() {
    let mut report = synthetic_finalizer_case(
        "owned-direct-service-stop-despite-container-refusal",
        DualControl::None,
    )
    .unwrap();
    let evidence = report
        .captures
        .first()
        .and_then(|raw| raw.stdout.parent())
        .and_then(Path::parent)
        .expect("evidence root")
        .to_path_buf();
    let publication = evidence.join("legacy-final-report");
    let sealed = render_final_report(&report);

    publish_sealed_report_legacy_into_health(
        &mut report,
        &publication,
        Instant::now() - Duration::from_millis(1),
    );

    assert_eq!(std::fs::read_to_string(&publication).unwrap(), sealed);
    assert_ne!(render_final_report(&report), sealed);
    assert!(report
        .health
        .iter()
        .any(|error| error == "publication exceeded absolute deadline"));
}

#[test]
fn native_harness_publication_failures_do_not_mutate_sealed_cleanup_report() {
    let mut report = synthetic_finalizer_case(
        "owned-direct-service-stop-despite-container-refusal",
        DualControl::None,
    )
    .unwrap();
    assert_fixture_health(&report);
    let sealed = render_final_report(&report);
    let evidence = report
        .captures
        .first()
        .and_then(|raw| raw.stdout.parent())
        .and_then(Path::parent)
        .expect("evidence root")
        .to_path_buf();
    let publication = evidence.join("final-report");
    std::fs::remove_file(&publication).unwrap();
    std::fs::create_dir(&publication).unwrap();

    let publication_status = publish_sealed_report(
        &report,
        &publication,
        Instant::now() - Duration::from_millis(1),
    );
    report.publication = publication_status;

    assert_eq!(render_final_report(&report), sealed);
    assert!(!report.publication.published);
    assert!(report.publication.deadline_exceeded);
    assert_eq!(
        report.publication.path.as_deref(),
        Some(publication.as_path())
    );
    assert!(
        report
            .publication
            .errors
            .iter()
            .any(|error| error.contains("evidence publication:")),
        "publication write error not retained separately"
    );
    assert!(
        report
            .publication
            .errors
            .iter()
            .any(|error| error == "publication exceeded absolute deadline"),
        "publication deadline not retained separately"
    );
    assert!(
        std::panic::catch_unwind(|| assert_fixture_health(&report)).is_err(),
        "ordinary success oracle accepted publication failure"
    );
}

#[test]
fn native_harness_successful_publication_reads_back_sealed_report() {
    let report = synthetic_finalizer_case(
        "owned-direct-service-stop-despite-container-refusal",
        DualControl::None,
    )
    .unwrap();
    assert_fixture_health(&report);
    let publication = report
        .publication
        .path
        .as_deref()
        .expect("publication path recorded");
    assert_eq!(
        std::fs::read_to_string(publication).unwrap(),
        render_final_report(&report)
    );
}

#[test]
fn native_harness_oversize_raw_artifact_kept_intact() {
    let report = synthetic_finalizer_case("oversize-raw-evidence", DualControl::None).unwrap();
    assert_fixture_health(&report);
    let oversize = report
        .captures
        .iter()
        .find(|raw| raw.phase == "oversized-raw")
        .expect("oversize capture registered");
    for path in [&oversize.stdout, &oversize.stderr] {
        assert!(std::fs::metadata(path).unwrap().len() > 262144);
    }
}

fn require_cleanup_identity<'a>(
    root: &Path,
    case: &str,
    generation: (u64, u64),
    receipt: &'a serde_json::Value,
) -> Result<&'a str> {
    use std::os::unix::fs::{FileTypeExt, MetadataExt};
    let id = receipt["id"].as_str().context("created ID missing")?;
    anyhow::ensure!(
        id.len() == 64 && id.bytes().all(|c| c.is_ascii_hexdigit()),
        "invalid created ID; retain fixture"
    );
    let meta = std::fs::symlink_metadata(root.join("podman.sock"))?;
    anyhow::ensure!(
        meta.file_type().is_socket()
            && meta.uid() == unsafe { libc::geteuid() }
            && (meta.dev(), meta.ino()) == generation
            && receipt["socket_dev"].as_u64() == Some(generation.0)
            && receipt["socket_ino"].as_u64() == Some(generation.1)
            && receipt["store"].as_str() == root.join("storage").to_str()
            && receipt["case"].as_str() == Some(case),
        "owned cleanup identity changed; retain fixture"
    );
    Ok(id)
}

#[test]
fn native_harness_replaced_identity_refusal() {
    use std::os::unix::fs::MetadataExt;
    let tmp = tempfile::tempdir().unwrap();
    let socket = tmp.path().join("podman.sock");
    let first = std::os::unix::net::UnixListener::bind(&socket).unwrap();
    let meta = std::fs::symlink_metadata(&socket).unwrap();
    let generation = (meta.dev(), meta.ino());
    let receipt = serde_json::json!({
        "id": "a".repeat(64), "socket_dev": generation.0, "socket_ino": generation.1,
        "store": tmp.path().join("storage"), "case": "synthetic"
    });
    assert!(require_cleanup_identity(tmp.path(), "synthetic", generation, &receipt).is_ok());
    std::fs::hard_link(&socket, tmp.path().join("original.sock")).unwrap();
    std::fs::remove_file(&socket).unwrap();
    let _replacement = std::os::unix::net::UnixListener::bind(&socket).unwrap();
    drop(first); // retain the original inode until replacement is allocated
    let sentinel = tmp.path().join("replacement-sentinel");
    std::fs::write(&sentinel, b"unowned").unwrap();
    let mut candidate_action = false;
    let result =
        require_cleanup_identity(tmp.path(), "synthetic", generation, &receipt).and_then(|_| {
            candidate_action = true;
            std::fs::remove_file(&sentinel)?;
            Ok(())
        });
    assert!(result.unwrap_err().to_string().contains("retain fixture"));
    assert!(!candidate_action && std::fs::read(&sentinel).unwrap() == b"unowned");
    println!(
        "NATIVE_HARNESS_CASE id=replaced-identity action_intercepted=true sentinel_preserved=true"
    );
}

#[test]
fn native_harness_cleanup_refuses_unqualified_native_proof() {
    use std::os::unix::fs::MetadataExt;
    let root = tempfile::tempdir().unwrap();
    let socket = root.path().join("podman.sock");
    let _listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
    let meta = std::fs::symlink_metadata(&socket).unwrap();
    let generation = (meta.dev(), meta.ino());
    let original = root.path().join("original-sentinel");
    let replacement = root.path().join("replacement-sentinel");
    std::fs::write(&original, b"original").unwrap();
    std::fs::write(&replacement, b"replacement").unwrap();
    let receipt = serde_json::json!({
        "id": "a".repeat(64), "socket_dev": generation.0, "socket_ino": generation.1,
        "store": root.path().join("storage"), "case": "synthetic"
    });
    std::fs::write(
        root.path().join("created-container.json"),
        serde_json::to_vec(&receipt).unwrap(),
    )
    .unwrap();
    let error = cleanup_created_container(root.path(), "synthetic", Some(generation)).unwrap_err();
    assert!(error
        .to_string()
        .contains("native container cleanup proof unavailable"));
    assert_eq!(std::fs::read(&original).unwrap(), b"original");
    assert_eq!(std::fs::read(&replacement).unwrap(), b"replacement");
    println!("NATIVE_HARNESS_CASE id=cleanup-native-proof-refusal action_intercepted=true sentinel_preserved=true");
}

// Both cases pass through run_native_fixture's actual container/provider cleanup
// boundary. The synthetic action only records the validated original ID; it
// cannot invoke Podman or remove either filesystem candidate.
#[derive(Debug, Default)]
struct CleanupCallbackObservations {
    entry_ids: Vec<String>,
    accepted_ids: Vec<String>,
    completed_ids: Vec<String>,
}

fn synthetic_orchestration_cleanup(
    child_observed: bool,
) -> Result<(
    Vec<String>,
    Vec<CleanupEvent>,
    bool,
    CleanupCallbackObservations,
)> {
    use std::os::unix::fs::MetadataExt;
    let root = tempfile::tempdir()?.keep();
    let case = "synthetic-orchestration";
    let socket = root.join("podman.sock");
    let _listener = std::os::unix::net::UnixListener::bind(&socket)?;
    let meta = std::fs::symlink_metadata(&socket)?;
    let generation = (meta.dev(), meta.ino());
    let original_id = "a".repeat(64);
    std::fs::write(root.join("original-sentinel"), b"original")?;
    std::fs::write(root.join("replacement-sentinel"), b"replacement")?;
    let sentinels_before = [
        std::fs::read(root.join("original-sentinel"))?,
        std::fs::read(root.join("replacement-sentinel"))?,
    ];
    anyhow::ensure!(
        sentinels_before == [b"original".to_vec(), b"replacement".to_vec()],
        "initial sentinel state changed"
    );
    std::fs::write(
        root.join("created-container.json"),
        serde_json::to_vec(&serde_json::json!({
            "id": original_id, "socket_dev": generation.0, "socket_ino": generation.1,
            "store": root.join("storage"), "case": case
        }))?,
    )?;
    let capture = root.join("child-capture");
    std::fs::create_dir(&capture)?;
    // The separately owned direct child is genuinely reaped. The missing
    // parent observation is only at the interception boundary, never a fake
    // live or unreapable process.
    let child = run_owned_command(
        synthetic_command("success"),
        Instant::now() + SYNTHETIC_OPERATION,
        &capture,
    )?;
    anyhow::ensure!(
        child.reaped && child.status.success(),
        "fixture child not reaped"
    );
    let provider = Service(OwnedChild::new(
        synthetic_command("finite-delay")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?,
    ));
    let mut failures = Vec::new();
    let mut trace = Vec::new();
    let mut callbacks = CleanupCallbackObservations::default();
    let provider_reaped = cleanup_container_and_provider(
        &root,
        case,
        Some(generation),
        true,
        child_observed.then_some(&child),
        Some(provider),
        &mut failures,
        |_, _, _, id| {
            callbacks.entry_ids.push(id.to_owned());
            anyhow::ensure!(
                id == "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
                    && id != "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
                "not literal original ID"
            );
            callbacks.accepted_ids.push(id.to_owned());
            callbacks.completed_ids.push(id.to_owned());
            Ok(())
        },
        |event| trace.push(event),
    );
    let sentinels_after = [
        std::fs::read(root.join("original-sentinel"))?,
        std::fs::read(root.join("replacement-sentinel"))?,
    ];
    anyhow::ensure!(sentinels_after == sentinels_before, "sentinels changed");
    println!(
        "NATIVE_CLEANUP_ORCHESTRATION observed={child_observed} root={} child_reaped={} provider_reaped={provider_reaped} trace={trace:?} failures={failures:?} callback_entry_count={} callback_accepted_count={} callback_completed_count={} callbacks={callbacks:?} sentinels_before={sentinels_before:?} sentinels_after={sentinels_after:?}",
        root.display(), child.reaped, callbacks.entry_ids.len(), callbacks.accepted_ids.len(), callbacks.completed_ids.len()
    );
    Ok((failures, trace, provider_reaped, callbacks))
}

#[test]
fn native_harness_cleanup_orchestration_unreaped_child() {
    let (failures, trace, provider_reaped, callbacks) =
        synthetic_orchestration_cleanup(false).unwrap();
    assert!(
        callbacks.entry_ids.is_empty(),
        "unexpected callback entry: {callbacks:?}"
    );
    assert!(
        callbacks.accepted_ids.is_empty(),
        "unexpected callback acceptance: {callbacks:?}"
    );
    assert!(
        callbacks.completed_ids.is_empty(),
        "unexpected callback completion: {callbacks:?}"
    );
    assert_eq!(
        trace,
        [CleanupEvent::ProviderStop, CleanupEvent::ProviderReaped],
        "unexpected candidate action or owned-provider order"
    );
    assert_eq!(
        failures,
        ["container cleanup refused: recursive child reap unproven"]
    );
    assert!(provider_reaped, "owned provider not reaped");
    println!("NATIVE_HARNESS_CASE id=container-unreaped-child container_actions=0 root_actions=0 provider_reaped=true");
}

#[test]
fn native_harness_cleanup_orchestration_original_id_control() {
    let (failures, trace, provider_reaped, callbacks) =
        synthetic_orchestration_cleanup(true).unwrap();
    assert!(failures.is_empty(), "control failures: {failures:?}");
    let original = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    assert_eq!(
        callbacks.entry_ids,
        [original.to_owned()],
        "missing or repeated original-ID callback entry"
    );
    assert_eq!(
        callbacks.accepted_ids,
        [original.to_owned()],
        "missing or repeated literal original-ID acceptance"
    );
    assert_eq!(
        callbacks.completed_ids,
        [original.to_owned()],
        "missing or repeated successful callback completion"
    );
    assert_eq!(
        trace,
        [
            CleanupEvent::ContainerAction(
                "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into()
            ),
            CleanupEvent::ProviderStop,
            CleanupEvent::ProviderReaped
        ]
    );
    assert!(provider_reaped, "owned provider not reaped");
    println!("NATIVE_HARNESS_CASE id=intercepted-original-identity-control container_actions=1 root_actions=0 provider_reaped=true");
}

#[test]
fn native_harness_cleanup_attempt_without_completion() {
    let report =
        synthetic_finalizer_case("container-attempt-is-not-completion", DualControl::None).unwrap();
    assert_fixture_health(&report);
    assert!(report.child_attempted && !report.parent_outcome_present);
    assert_eq!(
        report.observation_fault,
        ParentObservationFault::LostAfterPositiveWait
    );
    assert_eq!(
        report.container.entered_ids.len(),
        0,
        "unexpected container callback entry"
    );
    assert_eq!(report.container.accepted_ids.len(), 0);
    assert_eq!(report.container.successful_ids.len(), 0);
    assert_eq!(
        (report.root_callback_entry, report.root_callback_completion),
        (0, 0)
    );
    assert_eq!(
        (report.candidate.entered, report.candidate.returned),
        (1, 1)
    );
    assert!(report.candidate.reaped && report.candidate.successful == 1);
    assert_eq!(report.fallback.observation.entered, 0);
    assert!(render_final_report(&report).contains("synthetic post-wait observation loss"));
    println!("NATIVE_HARNESS_CASE id=container-attempt-is-not-completion container_actions=0 root_actions=0 provider_reaped=true");
}

#[test]
fn native_harness_owned_provider_stop_after_container_refusal() {
    let report = synthetic_finalizer_case(
        "owned-direct-service-stop-despite-container-refusal",
        DualControl::None,
    )
    .unwrap();
    assert_fixture_health(&report);
    assert_eq!(
        report.observation_fault,
        ParentObservationFault::WithheldForProviderControl
    );
    assert_eq!(report.container.entered_ids.len(), 0);
    assert_eq!(report.container.accepted_ids.len(), 0);
    assert_eq!(report.container.successful_ids.len(), 0);
    assert_eq!(
        (report.root_callback_entry, report.root_callback_completion),
        (0, 0)
    );
    assert_eq!(
        (report.candidate.entered, report.candidate.returned),
        (1, 1),
        "candidate provider shutdown missing"
    );
    assert!(report.candidate.reaped && report.candidate.successful == 1);
    assert_eq!(report.fallback.observation.entered, 0);
    println!("NATIVE_HARNESS_CASE id=owned-direct-service-stop-despite-container-refusal container_actions=0 root_actions=0 provider_reaped=true");
}

// Only sealed reports may be rendered or used by the behavioral oracles.
fn assert_fixture_health(report: &FinalReport) {
    assert!(
        report.health.is_empty(),
        "incomplete fixture: {:?}",
        report.health
    );
    assert!(report.root_refused && report.root_retained);
    assert!(report.actual_child_reaped);
    assert!(report.candidate.reaped || report.fallback.reaped);
    assert!(
        report.publication.published,
        "publication did not preserve sealed report: {:?}",
        report.publication
    );
    assert!(
        !report.publication.deadline_exceeded,
        "publication exceeded deadline: {:?}",
        report.publication
    );
    assert!(
        report.publication.errors.is_empty(),
        "publication recorded errors: {:?}",
        report.publication
    );
}

fn assert_capture_contract(
    report: &FinalReport,
    expected: &[CaptureRefs],
    fallback_raw: &CaptureRefs,
    control: DualControl,
) {
    for raw in expected {
        assert!(
            report.captures.iter().any(|r| r.stdout == raw.stdout),
            "raw stdout reference lost"
        );
        assert!(
            report.captures.iter().any(|r| r.stderr == raw.stderr),
            "raw stderr reference lost"
        );
    }
    if control == DualControl::Fallback {
        let failure = report
            .failures
            .iter()
            .find(|f| f.origin == FailureOrigin::InjectedAfterOperation)
            .expect("fallback error chain lost from sealed report");
        assert!(
            failure.raw.iter().any(|r| r.stdout == fallback_raw.stdout),
            "fallback stdout reference lost"
        );
        assert!(
            failure.raw.iter().any(|r| r.stderr == fallback_raw.stderr),
            "fallback stderr reference lost"
        );
        assert!(format!("{:#}", failure.error).contains("post-operation diagnostic cause"));
    }
    assert!(report.failures.windows(2).all(|w| w[0].phase <= w[1].phase));
    assert!(report.events.windows(2).all(|w| w[0].0 < w[1].0));
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DualControl {
    None,
    Nonzero,
    Panic,
    Stdout,
    Stderr,
    Both,
    Fallback,
}
impl DualControl {
    const ALL: [Self; 6] = [
        Self::Nonzero,
        Self::Panic,
        Self::Stdout,
        Self::Stderr,
        Self::Both,
        Self::Fallback,
    ];
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ParentObservationFault {
    None,
    LostAfterPositiveWait,
    WithheldForProviderControl,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum FixturePhase {
    Setup,
    RecursiveChild,
    Capture,
    Excerpt,
    ContainerCleanup,
    ProviderCandidate,
    BoundaryPanic,
    ProviderFallback,
    RootDiagnostics,
    RootRefusal,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FailureOrigin {
    ActualOperation,
    CaughtUnwind,
    MissingProof,
    InjectedAfterOperation,
}

#[derive(Clone, Debug)]
struct CaptureRefs {
    phase: String,
    stdout: PathBuf,
    stderr: PathBuf,
}

struct PhaseFailure {
    id: usize,
    phase: FixturePhase,
    origin: FailureOrigin,
    error: anyhow::Error,
    raw: Vec<CaptureRefs>,
    event_sequence: usize,
}

struct EvidenceOwner {
    directory: PathBuf,
    directory_handle: File,
    captures: std::cell::RefCell<Vec<CaptureRefs>>,
}

impl EvidenceOwner {
    fn new() -> Result<Self> {
        let directory = tempfile::tempdir()?.keep();
        let directory_handle = File::open(&directory)?;
        Ok(Self {
            directory,
            directory_handle,
            captures: Default::default(),
        })
    }

    fn register(&self, phase: &str, stdout: PathBuf, stderr: PathBuf) -> CaptureRefs {
        let raw = CaptureRefs {
            phase: phase.into(),
            stdout,
            stderr,
        };
        self.captures.borrow_mut().push(raw.clone());
        raw
    }

    fn phase_dir(&self, phase: &str) -> Result<PathBuf> {
        let dir = self.directory.join(phase);
        self.register(phase, dir.join("stdout"), dir.join("stderr"));
        std::fs::create_dir(&dir)?;
        Ok(dir)
    }
}

#[derive(Default, Debug)]
struct ShutdownObservation {
    entered: usize,
    returned: usize,
    successful: usize,
    reaped: bool,
    status: Option<ExitStatus>,
    error: Option<String>,
}

struct ProviderLease {
    service: Option<Service>,
    deadline: Instant,
    candidate: ShutdownObservation,
    fallback: ShutdownObservation,
    raw: CaptureRefs,
}

impl ProviderLease {
    fn new(service: Option<Service>, raw: CaptureRefs, deadline: Instant) -> Self {
        Self {
            service,
            raw,
            deadline,
            candidate: Default::default(),
            fallback: Default::default(),
        }
    }

    fn reap_state(&self) -> ReapState {
        match self.service.as_ref() {
            None => ReapState::NoService,
            Some(service) if service.0.reaped => ReapState::Positive,
            Some(_) => ReapState::Unproven,
        }
    }
}

trait ProviderAccess {
    fn with_provider<R>(
        self,
        f: impl FnOnce(&mut Option<Service>, &mut ShutdownObservation, Instant) -> R,
    ) -> R;
}

impl ProviderAccess for Option<Service> {
    fn with_provider<R>(
        mut self,
        f: impl FnOnce(&mut Option<Service>, &mut ShutdownObservation, Instant) -> R,
    ) -> R {
        f(
            &mut self,
            &mut ShutdownObservation::default(),
            Instant::now() + REAP_RESERVE,
        )
    }
}

impl ProviderAccess for &mut ProviderLease {
    fn with_provider<R>(
        self,
        f: impl FnOnce(&mut Option<Service>, &mut ShutdownObservation, Instant) -> R,
    ) -> R {
        f(&mut self.service, &mut self.candidate, self.deadline)
    }
}

struct BorrowedProviderView<'a> {
    lease: &'a mut ProviderLease,
    withheld: bool,
}
impl ProviderAccess for BorrowedProviderView<'_> {
    fn with_provider<R>(
        self,
        f: impl FnOnce(&mut Option<Service>, &mut ShutdownObservation, Instant) -> R,
    ) -> R {
        if self.withheld {
            f(&mut None, &mut self.lease.candidate, self.lease.deadline)
        } else {
            self.lease.with_provider(f)
        }
    }
}

#[derive(Default, Debug)]
struct TerminalActionObservation {
    entered_ids: Vec<String>,
    accepted_ids: Vec<String>,
    returned_errors: Vec<String>,
    successful_ids: Vec<String>,
}

struct FixtureInput<'a> {
    root: &'a Path,
    case: &'a str,
    root_generation: (u64, u64),
    socket_generation: Option<(u64, u64)>,
    setup: std::thread::Result<Result<()>>,
    child_attempted: bool,
    child_out: Option<&'a CommandOutcome>,
    actual_child_witness: Option<&'a CommandOutcome>,
    observation_fault: ParentObservationFault,
    evidence: &'a EvidenceOwner,
    native_mountinfo: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RootStageState {
    NotStarted,
    Started,
    Complete,
    UnavailableAfterUnwind,
}

struct IntermediateReport {
    failures: Vec<PhaseFailure>,
    captures: Vec<CaptureRefs>,
    events: Vec<(usize, FixturePhase, String)>,
    dispatch: Vec<CleanupEvent>,
    container: TerminalActionObservation,
    root_stage: RootStageState,
    root_retained: bool,
    health: Vec<String>,
}

impl IntermediateReport {
    fn event(&mut self, phase: FixturePhase, detail: &str) -> usize {
        let sequence = self.events.len();
        self.events.push((sequence, phase, detail.into()));
        sequence
    }

    fn failure(
        &mut self,
        phase: FixturePhase,
        origin: FailureOrigin,
        error: anyhow::Error,
        raw: Vec<CaptureRefs>,
    ) -> usize {
        let sequence = self.event(phase, &format!("{error:#}"));
        let id = self.failures.len();
        self.failures.push(PhaseFailure {
            id,
            phase,
            origin,
            error,
            raw,
            event_sequence: sequence,
        });
        id
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ReapState {
    NoService,
    Positive,
    Unproven,
}

enum FallbackReturn {
    Pending,
    NoService,
    NotNeededPositive,
    NotEnteredDeadline,
    Completed(Result<ExitStatus>),
}
struct FallbackCompletion {
    returned: FallbackReturn,
    reap_before: ReapState,
    reap_after: ReapState,
    raw: Vec<CaptureRefs>,
    panic: Option<String>,
    post_operation_error: Option<anyhow::Error>,
}

#[derive(Debug)]
struct FallbackSummary {
    observation: ShutdownObservation,
    reaped: bool,
    reap_before: ReapState,
    reap_after: ReapState,
    result: String,
    error_ids: Vec<usize>,
}

#[derive(Debug, Default)]
struct ReportPublication {
    path: Option<PathBuf>,
    published: bool,
    deadline_exceeded: bool,
    errors: Vec<String>,
}

struct FinalReport {
    failures: Vec<PhaseFailure>,
    events: Vec<(usize, FixturePhase, String)>,
    captures: Vec<CaptureRefs>,
    candidate: ShutdownObservation,
    fallback: FallbackSummary,
    dispatch: Vec<CleanupEvent>,
    container: TerminalActionObservation,
    child_attempted: bool,
    parent_outcome_present: bool,
    observation_fault: ParentObservationFault,
    actual_child_reaped: bool,
    root_callback_entry: usize,
    root_callback_completion: usize,
    root_refused: bool,
    root_retained: bool,
    health: Vec<String>,
    publication: ReportPublication,
}

fn panic_message(panic: &(dyn std::any::Any + Send)) -> String {
    panic
        .downcast_ref::<String>()
        .map(String::as_str)
        .or_else(|| panic.downcast_ref::<&str>().copied())
        .unwrap_or("non-string panic")
        .to_owned()
}

fn complete_root_stage(input: &FixtureInput<'_>, draft: &mut IntermediateReport) {
    use std::os::unix::fs::MetadataExt;
    if draft.root_stage == RootStageState::Complete {
        return;
    }
    if draft.root_stage == RootStageState::Started {
        draft.root_stage = RootStageState::UnavailableAfterUnwind;
        draft.health.push("root diagnostic interrupted".into());
    } else {
        draft.root_stage = RootStageState::Started;
        draft.event(FixturePhase::RootDiagnostics, "root observation started");
        match std::fs::symlink_metadata(input.root) {
            Ok(meta) if meta.is_dir() && (meta.dev(), meta.ino()) == input.root_generation => {
                draft.root_retained = true
            }
            result => {
                draft.failure(
                    FixturePhase::RootDiagnostics,
                    FailureOrigin::MissingProof,
                    anyhow::anyhow!(
                        "fixture root generation changed/vanished; retained: {result:?}"
                    ),
                    draft.captures.clone(),
                );
            }
        }
        if input.native_mountinfo {
            match std::fs::read_to_string("/proc/self/mountinfo") {
                Ok(mounts) => {
                    if mounts.lines().any(|line| {
                        line.split_whitespace().nth(4).is_some_and(|point| {
                            point == input.root.to_string_lossy()
                                || point.starts_with(&format!("{}/", input.root.display()))
                        })
                    }) {
                        draft.failure(
                            FixturePhase::RootDiagnostics,
                            FailureOrigin::MissingProof,
                            anyhow::anyhow!("native mount still attached; retained"),
                            draft.captures.clone(),
                        );
                    }
                }
                Err(error) => {
                    draft.failure(
                        FixturePhase::RootDiagnostics,
                        FailureOrigin::ActualOperation,
                        error.into(),
                        draft.captures.clone(),
                    );
                }
            }
        }
        draft.root_stage = RootStageState::Complete;
    }
    if !draft
        .failures
        .iter()
        .any(|f| f.phase == FixturePhase::RootRefusal)
    {
        draft.failure(FixturePhase::RootRefusal, FailureOrigin::MissingProof,
            anyhow::anyhow!("root removal refused: native descendant/mount and original guard/WORK proof unavailable; retained"), draft.captures.clone());
    }
}

fn finalize_fixture(
    input: &FixtureInput<'_>,
    provider: &mut ProviderLease,
    draft: &mut IntermediateReport,
    action: impl FnOnce(
        &Path,
        &str,
        Option<(u64, u64)>,
        &str,
        &mut TerminalActionObservation,
    ) -> Result<()>,
    excerpt: &mut dyn FnMut(&Path) -> Result<String>,
    withheld: bool,
) {
    let mut stderr_text = None;
    if let Some(out) = input.child_out {
        for (channel, path) in [("stdout", &out.stdout), ("stderr", &out.stderr)] {
            match excerpt(path) {
                Ok(text) => {
                    if channel == "stderr" {
                        stderr_text = Some(text);
                    }
                }
                Err(error) => {
                    draft.failure(
                        FixturePhase::Excerpt,
                        FailureOrigin::ActualOperation,
                        error.context(format!("{channel} excerpt unreadable")),
                        draft.captures.clone(),
                    );
                }
            }
        }
        if !out.reaped
            || out.timed_out
            || (!out.status.success() && input.case != "fail-before-start")
        {
            draft.failure(
                FixturePhase::RecursiveChild,
                FailureOrigin::ActualOperation,
                anyhow::anyhow!(
                    "recursive child: status={:?} timed_out={} reaped={}",
                    out.status,
                    out.timed_out,
                    out.reaped
                ),
                draft.captures.clone(),
            );
        } else if input.case == "fail-before-start"
            && (out.status.success()
                || !stderr_text
                    .as_deref()
                    .is_some_and(|s| s.contains("controlled native child failure")))
        {
            draft.failure(
                FixturePhase::RecursiveChild,
                FailureOrigin::MissingProof,
                anyhow::anyhow!(
                    "expected controlled failure missing: status={:?}",
                    out.status
                ),
                draft.captures.clone(),
            );
        }
    } else if input.child_attempted {
        draft.failure(
            FixturePhase::RecursiveChild,
            FailureOrigin::MissingProof,
            anyhow::anyhow!("recursive child completion/reap unproven"),
            draft.captures.clone(),
        );
    }
    draft.event(FixturePhase::ContainerCleanup, "shared cleanup entered");
    let mut failures = Vec::new();
    let callbacks = &mut draft.container;
    let dispatch = &mut draft.dispatch;
    cleanup_container_and_provider(
        input.root,
        input.case,
        input.socket_generation,
        input.child_attempted,
        input.child_out,
        BorrowedProviderView {
            lease: provider,
            withheld,
        },
        &mut failures,
        |root, case, generation, id| match std::panic::catch_unwind(std::panic::AssertUnwindSafe(
            || action(root, case, generation, id, callbacks),
        )) {
            Ok(result) => result,
            Err(panic) => Err(anyhow::anyhow!(
                "container callback panic: {}",
                panic_message(&*panic)
            )),
        },
        |event| dispatch.push(event),
    );
    for failure in failures {
        let phase = if failure.starts_with("service shutdown/reap:") {
            FixturePhase::ProviderCandidate
        } else {
            FixturePhase::ContainerCleanup
        };
        draft.failure(
            phase,
            FailureOrigin::ActualOperation,
            anyhow::anyhow!(failure),
            draft.captures.clone(),
        );
    }
    draft.event(
        FixturePhase::ProviderCandidate,
        "candidate provider phase returned",
    );
    complete_root_stage(input, draft);
}

fn finish_provider_fallback(
    provider: &mut ProviderLease,
    completion: &mut FallbackCompletion,
    draft: &mut IntermediateReport,
) {
    draft.event(FixturePhase::ProviderFallback, "fallback decision");
    completion.returned = match provider.reap_state() {
        ReapState::NoService => FallbackReturn::NoService,
        ReapState::Positive => FallbackReturn::NotNeededPositive,
        ReapState::Unproven if Instant::now() >= provider.deadline => {
            FallbackReturn::NotEnteredDeadline
        }
        ReapState::Unproven => {
            let result = provider
                .service
                .as_mut()
                .expect("retained owned service")
                .shutdown_recorded_until(provider.deadline, &mut provider.fallback);
            FallbackReturn::Completed(result)
        }
    };
    completion.reap_after = provider.reap_state();
}

fn merge_fallback(
    draft: &mut IntermediateReport,
    completion: FallbackCompletion,
    observation: ShutdownObservation,
) -> FallbackSummary {
    let mut error_ids = Vec::new();
    let result = match completion.returned {
        FallbackReturn::Completed(Err(error)) => {
            draft.health.push("actual fallback operation error".into());
            error_ids.push(draft.failure(
                FixturePhase::ProviderFallback,
                FailureOrigin::ActualOperation,
                error,
                completion.raw.clone(),
            ));
            "ReturnedError".into()
        }
        FallbackReturn::Completed(Ok(status)) => format!("ReturnedSuccess({status:?})"),
        FallbackReturn::Pending => "UnwoundBeforeReturn".into(),
        FallbackReturn::NoService => "NoService".into(),
        FallbackReturn::NotNeededPositive => "NotNeededPositive".into(),
        FallbackReturn::NotEnteredDeadline => {
            draft.health.push("fallback deadline exhausted".into());
            error_ids.push(draft.failure(
                FixturePhase::ProviderFallback,
                FailureOrigin::MissingProof,
                anyhow::anyhow!("fallback not entered before absolute deadline"),
                completion.raw.clone(),
            ));
            "NotEnteredDeadline".into()
        }
    };
    if let Some(panic) = completion.panic {
        draft.health.push("fallback unwind".into());
        error_ids.push(draft.failure(
            FixturePhase::ProviderFallback,
            FailureOrigin::CaughtUnwind,
            anyhow::anyhow!(panic),
            completion.raw.clone(),
        ));
    }
    if let Some(error) = completion.post_operation_error {
        error_ids.push(draft.failure(
            FixturePhase::ProviderFallback,
            FailureOrigin::InjectedAfterOperation,
            error,
            completion.raw.clone(),
        ));
    }
    if completion.reap_after == ReapState::Unproven {
        draft.health.push("provider positive reap unproven".into());
        error_ids.push(draft.failure(
            FixturePhase::ProviderFallback,
            FailureOrigin::MissingProof,
            anyhow::anyhow!("provider positive reap unproven"),
            completion.raw,
        ));
    }
    FallbackSummary {
        observation,
        reaped: completion.reap_after == ReapState::Positive,
        reap_before: completion.reap_before,
        reap_after: completion.reap_after,
        result,
        error_ids,
    }
}

fn finish_fixture_report(
    mut input: FixtureInput<'_>,
    provider: &mut ProviderLease,
    action: impl FnOnce(
        &Path,
        &str,
        Option<(u64, u64)>,
        &str,
        &mut TerminalActionObservation,
    ) -> Result<()>,
    excerpt: &mut dyn FnMut(&Path) -> Result<String>,
    control: DualControl,
) -> FinalReport {
    let mut draft = IntermediateReport {
        failures: Vec::new(),
        captures: input.evidence.captures.borrow().clone(),
        events: Vec::new(),
        dispatch: Vec::new(),
        container: Default::default(),
        root_stage: RootStageState::NotStarted,
        root_retained: false,
        health: Vec::new(),
    };
    let setup = std::mem::replace(&mut input.setup, Ok(Ok(())));
    match setup {
        Ok(Ok(())) => (),
        Ok(Err(error)) => {
            draft.failure(
                FixturePhase::Setup,
                FailureOrigin::ActualOperation,
                error,
                draft.captures.clone(),
            );
        }
        Err(panic) => {
            draft.failure(
                FixturePhase::Setup,
                FailureOrigin::CaughtUnwind,
                anyhow::anyhow!("primary panic: {}", panic_message(&*panic)),
                draft.captures.clone(),
            );
        }
    }
    if let Err(panic) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        finalize_fixture(
            &input,
            provider,
            &mut draft,
            action,
            excerpt,
            control == DualControl::Fallback,
        )
    })) {
        draft.health.push("unexpected finalizer unwind".into());
        draft.failure(
            FixturePhase::BoundaryPanic,
            FailureOrigin::CaughtUnwind,
            anyhow::anyhow!(panic_message(&*panic)),
            draft.captures.clone(),
        );
    }
    let state = provider.reap_state();
    let mut completion = FallbackCompletion {
        returned: FallbackReturn::Pending,
        reap_before: state,
        reap_after: state,
        raw: vec![provider.raw.clone()],
        panic: None,
        post_operation_error: None,
    };
    if let Err(panic) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        finish_provider_fallback(provider, &mut completion, &mut draft)
    })) {
        completion.panic = Some(panic_message(&*panic));
        completion.reap_after = provider.reap_state();
    }
    if control == DualControl::Fallback {
        let evidence_complete = draft
            .captures
            .iter()
            .all(|raw| [&raw.stdout, &raw.stderr].iter().all(|p| p.is_file()));
        if matches!(completion.returned, FallbackReturn::Completed(Ok(_)))
            && completion.reap_after == ReapState::Positive
            && evidence_complete
            && Instant::now() < provider.deadline
        {
            completion.post_operation_error = Some(
                anyhow::anyhow!("post-operation diagnostic cause")
                    .context("injected fallback diagnostic"),
            );
        } else {
            draft
                .health
                .push("post-operation control prerequisites incomplete".into());
        }
    }
    if draft.root_stage != RootStageState::Complete {
        complete_root_stage(&input, &mut draft);
    }
    let fallback = merge_fallback(
        &mut draft,
        completion,
        std::mem::take(&mut provider.fallback),
    );
    if Instant::now() >= provider.deadline {
        draft
            .health
            .push("absolute fixture deadline exhausted".into());
    }
    if let Some(out) = input.actual_child_witness {
        if !out.reaped || out.timed_out {
            draft.health.push("actual observed child incomplete".into());
        }
    }
    for raw in &draft.captures {
        for path in [&raw.stdout, &raw.stderr] {
            match std::fs::metadata(path) {
                Ok(meta) if meta.is_file() => (),
                result => draft.health.push(format!(
                    "raw evidence incomplete {}: {result:?}",
                    path.display()
                )),
            }
        }
    }
    draft.failures.sort_by_key(|failure| failure.phase);
    FinalReport {
        failures: draft.failures,
        events: draft.events,
        captures: draft.captures,
        candidate: std::mem::take(&mut provider.candidate),
        fallback,
        dispatch: draft.dispatch,
        container: draft.container,
        child_attempted: input.child_attempted,
        parent_outcome_present: input.child_out.is_some(),
        observation_fault: input.observation_fault,
        actual_child_reaped: input.actual_child_witness.is_some_and(|out| out.reaped),
        root_callback_entry: 0,
        root_callback_completion: 0,
        root_refused: true,
        root_retained: draft.root_retained,
        health: draft.health,
        publication: ReportPublication::default(),
    }
}

fn render_final_report(report: &FinalReport) -> String {
    let mut text = format!("sealed=true health={:?} candidate={:?} fallback={:?} dispatch={:?} container={:?} chronology={:?}\n",
        report.health, report.candidate, report.fallback, report.dispatch, report.container, report.events);
    for failure in &report.failures {
        text.push_str(&format!(
            "failure={} phase={:?} origin={:?} event={} error={:#} raw={:?}\n",
            failure.id,
            failure.phase,
            failure.origin,
            failure.event_sequence,
            failure.error,
            failure.raw
        ));
    }
    for raw in &report.captures {
        text.push_str(&format!(
            "raw phase={} stdout={} stderr={}\n",
            raw.phase,
            raw.stdout.display(),
            raw.stderr.display()
        ));
    }
    text
}

fn publish_sealed_report(
    report: &FinalReport,
    publication: &Path,
    deadline: Instant,
) -> ReportPublication {
    let rendered = render_final_report(report);
    let mut status = ReportPublication {
        path: Some(publication.to_path_buf()),
        published: false,
        deadline_exceeded: false,
        errors: Vec::new(),
    };
    if let Err(error) = std::fs::write(publication, rendered) {
        status
            .errors
            .push(format!("evidence publication: {error:#}"));
    } else {
        status.published = true;
    }
    if Instant::now() >= deadline {
        status.deadline_exceeded = true;
        status
            .errors
            .push("publication exceeded absolute deadline".into());
    }
    status
}

fn publish_sealed_report_legacy_into_health(
    report: &mut FinalReport,
    publication: &Path,
    deadline: Instant,
) {
    let rendered = render_final_report(report);
    if let Err(error) = std::fs::write(publication, rendered) {
        report
            .health
            .push(format!("evidence publication: {error:#}"));
    }
    if Instant::now() >= deadline {
        report
            .health
            .push("publication exceeded absolute deadline".into());
    }
}

fn prepare_oversized_raw_evidence(evidence: &EvidenceOwner) -> Result<()> {
    let oversized = evidence.directory.join("oversized-raw");
    std::fs::create_dir_all(&oversized)?;
    evidence.register(
        "oversized-raw",
        oversized.join("stdout"),
        oversized.join("stderr"),
    );
    std::fs::write(oversized.join("stdout"), vec![b'x'; 300_000])?;
    std::fs::write(oversized.join("stderr"), vec![b'y'; 300_000])?;
    Ok(())
}

#[test]
fn oversized_raw_setup_io_failure_precedes_provider_capture() -> Result<()> {
    let evidence = EvidenceOwner::new()?;
    std::fs::create_dir_all(evidence.directory.join("oversized-raw/stderr"))?;
    let error = prepare_oversized_raw_evidence(&evidence)
        .expect_err("a directory cannot receive raw stderr bytes");
    assert_eq!(
        error
            .downcast_ref::<std::io::Error>()
            .expect("actual I/O error")
            .kind(),
        std::io::ErrorKind::IsADirectory,
    );
    assert!(!evidence.directory.join("provider").exists());
    assert!(evidence
        .captures
        .borrow()
        .iter()
        .all(|raw| raw.phase != "provider"));
    Ok(())
}

fn synthetic_finalizer_case(case: &str, control: DualControl) -> Result<FinalReport> {
    use std::os::unix::fs::MetadataExt;
    let start = Instant::now();
    let deadline = start + Duration::from_secs(5);
    let root = tempfile::tempdir()?.keep();
    let _root_handle = File::open(&root)?;
    let meta = std::fs::symlink_metadata(&root)?;
    let root_generation = (meta.dev(), meta.ino());
    let evidence = EvidenceOwner::new()?;
    anyhow::ensure!(
        !evidence.directory.starts_with(&root) && !root.starts_with(&evidence.directory),
        "evidence inside target"
    );
    let socket = root.join("podman.sock");
    let _listener = std::os::unix::net::UnixListener::bind(&socket)?;
    let socket_meta = std::fs::symlink_metadata(&socket)?;
    let generation = (socket_meta.dev(), socket_meta.ino());
    std::fs::write(root.join("original-sentinel"), b"original")?;
    std::fs::write(root.join("replacement-sentinel"), b"replacement")?;
    std::fs::write(
        root.join("created-container.json"),
        serde_json::to_vec(&serde_json::json!({
            "id": "a".repeat(64), "socket_dev": generation.0, "socket_ino": generation.1,
            "store": root.join("storage"), "case": case
        }))?,
    )?;
    let capture = evidence.phase_dir("child")?;
    let dual = case == "dual-failure";
    let child = run_owned_command(
        synthetic_command(if dual { "nonzero" } else { "success" }),
        (Instant::now() + SYNTHETIC_OPERATION).min(deadline - REAP_RESERVE),
        &capture,
    )?;
    anyhow::ensure!(child.reaped && !child.timed_out, "real child reap unproven");
    if case == "oversize-raw-evidence" {
        prepare_oversized_raw_evidence(&evidence)?;
    }
    let phase = evidence.phase_dir("provider")?;
    let provider_raw = evidence
        .captures
        .borrow()
        .last()
        .expect("registered provider")
        .clone();
    let mut command = synthetic_command("finite-delay");
    command
        .stdout(Stdio::from(capture_file(&phase.join("stdout"))?))
        .stderr(Stdio::from(capture_file(&phase.join("stderr"))?));
    let mut provider = ProviderLease::new(
        Some(Service(OwnedChild::new(command.spawn()?))),
        provider_raw.clone(),
        deadline,
    );
    // Everything after spawning is caught until the same-lease epilogue finishes.
    let setup = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| -> Result<()> {
        if control == DualControl::Panic {
            panic!("primary setup error");
        }
        if dual {
            require_success(&child, "actual controlled primary").context("primary setup error")
        } else if case == "container-attempt-is-not-completion" {
            bail!("synthetic post-wait observation loss")
        } else {
            Ok(())
        }
    }));
    let fault = if dual {
        ParentObservationFault::None
    } else if case == "container-attempt-is-not-completion" {
        ParentObservationFault::LostAfterPositiveWait
    } else {
        ParentObservationFault::WithheldForProviderControl
    };
    let mut reader = |path: &Path| -> Result<String> {
        let stdout = path == child.stdout;
        if control == DualControl::Both
            || control == DualControl::Fallback
            || (stdout && control == DualControl::Stdout)
            || (!stdout && control == DualControl::Stderr)
        {
            bail!("controlled excerpt read diagnostic");
        }
        bounded_excerpt(path)
    };
    let expected_raw = evidence.captures.borrow().clone();
    let mut report = finish_fixture_report(
        FixtureInput {
            root: &root,
            case,
            root_generation,
            socket_generation: Some(generation),
            setup,
            child_attempted: true,
            child_out: dual.then_some(&child),
            actual_child_witness: Some(&child),
            observation_fault: fault,
            evidence: &evidence,
            native_mountinfo: false,
        },
        &mut provider,
        |_, _, _, id, observations| {
            observations.entered_ids.push(id.to_owned());
            anyhow::ensure!(
                id == "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
                    && id != "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
                "not literal original ID"
            );
            observations.accepted_ids.push(id.to_owned());
            if dual {
                observations
                    .returned_errors
                    .push("cleanup verification error".into());
                bail!("cleanup verification error");
            }
            observations.successful_ids.push(id.to_owned());
            Ok(())
        },
        &mut reader,
        control,
    );

    let publication = evidence.directory.join("final-report");
    let publication_status = publish_sealed_report(&report, &publication, deadline);
    report.publication = publication_status;
    println!("FIXTURE_FINAL case={case} control={control:?} root={} evidence={} child_reaped={} candidate_entry={} candidate_return={} candidate_reaped={} fallback_entry={} fallback_return={} fallback_reaped={} container_entry={} container_accepted={} container_success={} health={:?} publication_published={} publication_deadline_exceeded={} publication_errors={:?} elapsed_us={} report={}",
        root.display(), evidence.directory.display(), child.reaped, report.candidate.entered, report.candidate.returned, report.candidate.reaped,
        report.fallback.observation.entered, report.fallback.observation.returned, report.fallback.reaped,
        report.container.entered_ids.len(), report.container.accepted_ids.len(), report.container.successful_ids.len(), report.health,
        report.publication.published, report.publication.deadline_exceeded, report.publication.errors,
        start.elapsed().as_micros(), publication.display());
    assert_fixture_health(&report);
    assert_eq!(std::fs::read(root.join("original-sentinel"))?, b"original");
    assert_eq!(
        std::fs::read(root.join("replacement-sentinel"))?,
        b"replacement"
    );
    assert_capture_contract(&report, &expected_raw, &provider_raw, control);
    Ok(report)
}

const NH1_CHILD_SELECTOR: &str = "headless::exclusions::native_tests::nh1_child_fixture_entry";
const NH1_OUTER_SELECTOR: &str =
    "headless::exclusions::native_tests::nh1_state_isolation_outer_entry";

struct Nh1Responder {
    handle: Option<std::thread::JoinHandle<Result<Vec<String>>>>,
    stop: Arc<std::sync::atomic::AtomicBool>,
    deadline: Instant,
}

impl Nh1Responder {
    fn finish(&mut self, shutdown: bool) -> Result<Vec<String>> {
        if shutdown {
            self.stop.store(true, std::sync::atomic::Ordering::Release);
        }
        while !self
            .handle
            .as_ref()
            .expect("responder handle")
            .is_finished()
        {
            if Instant::now() >= self.deadline {
                // Only the parent has authority to reap this test process.
                // It retains the root when the child fails or is terminated.
                std::process::abort();
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        self.handle
            .take()
            .expect("responder handle")
            .join()
            .map_err(|_| anyhow::anyhow!("fake responder panicked"))?
    }
}

impl Drop for Nh1Responder {
    fn drop(&mut self) {
        if self.handle.is_some() {
            let result = self.finish(true);
            if std::thread::panicking() {
                // This is an observed join, not a dropped JoinHandle on unwind.
                println!("NH1_RESPONDER_JOINED_AFTER_PANIC result={result:?}");
            } else if let Err(error) = result {
                panic!("fake responder cleanup: {error:#}");
            }
        }
    }
}

fn nh1_parent_case(case: &str) -> Result<String> {
    use std::os::unix::fs::MetadataExt;
    let root = tempfile::tempdir()?;
    let path = root.path().canonicalize()?;
    let meta = std::fs::symlink_metadata(&path)?;
    anyhow::ensure!(
        meta.is_dir() && meta.uid() == unsafe { libc::geteuid() } && meta.mode() & 0o022 == 0,
        "private NH1 root not owned"
    );
    let capture = path.join("capture");
    std::fs::create_dir(&capture)?;
    let cwd = std::env::current_dir()?;
    let keys = [
        "DOCKER_HOST",
        "CONTAINER_HOST",
        "DOCKER_CONTEXT",
        "XDG_RUNTIME_DIR",
    ];
    let env_before: Vec<_> = keys.iter().map(std::env::var_os).collect();
    let mut command = Command::new(std::env::current_exe()?);
    command
        .arg("--exact")
        .arg(NH1_CHILD_SELECTOR)
        .arg("--nocapture")
        .current_dir(&path)
        .env_clear()
        .env("QUMA_NATIVE_HARNESS_NH1_CASE", case)
        .env("QUMA_NATIVE_HARNESS_NH1_ROOT", &path)
        .env("DOCKER_HOST", "unix://podman.sock")
        .env("XDG_RUNTIME_DIR", path.join("xdg-runtime"))
        .env("HOME", &path)
        .env("TMPDIR", &path);
    let stdout_path = capture.join("stdout");
    let stderr_path = capture.join("stderr");
    command.stdout(Stdio::from(capture_file(&stdout_path)?));
    command.stderr(Stdio::from(capture_file(&stderr_path)?));
    let mut owned = match command.spawn() {
        Ok(child) => OwnedChild::new(child),
        Err(error) => {
            let retained = root.keep();
            bail!("NH1 child spawn failed; retained {retained:?}: {error:#}");
        }
    };
    let deadline = Instant::now() + SYNTHETIC_OPERATION;
    let mut observed_live = false;
    let mut wait_error = None;
    let wait_result: Result<(Option<std::process::ExitStatus>, bool)> = (|| {
        let result = loop {
            match owned.child.try_wait() {
                Ok(Some(status)) => {
                    owned.reaped = true;
                    break (Some(status), false);
                }
                Err(error) => {
                    wait_error = Some(error);
                    break (None, false);
                }
                Ok(None) => {}
            }
            if !observed_live && path.join("private-ready").exists() {
                observed_live = std::env::current_dir()? == cwd
                    && keys.iter().map(std::env::var_os).collect::<Vec<_>>() == env_before;
                std::fs::write(path.join("parent-observed"), b"observed live child")?;
            }
            if Instant::now() >= deadline {
                break (None, true);
            }
            std::thread::sleep(Duration::from_millis(2));
        };
        Ok(result)
    })();
    let (status, timed_out) = match wait_result {
        Ok(value) => value,
        Err(primary) => match owned.terminate_and_reap() {
            Ok(status) => {
                let retained = root.keep();
                bail!("NH1 child observation failed; retained {retained:?}: primary={primary:#}, cleanup=reaped {status:?}");
            }
            Err(cleanup) => {
                let retained = root.keep();
                bail!("NH1 child observation and reap failed; retained {retained:?}: primary={primary:#}, cleanup={cleanup:#}");
            }
        },
    };
    let status = match status {
        Some(status) => status,
        None => match owned.terminate_and_reap() {
            Ok(status) => status,
            Err(error) => {
                let retained = root.keep();
                bail!("NH1 direct child reap uncertain; retained {retained:?}: primary={wait_error:?}, cleanup={error:#}");
            }
        },
    };
    let out = CommandOutcome {
        status,
        stdout: stdout_path,
        stderr: stderr_path,
        timed_out,
        reaped: owned.reaped,
    };
    let stdout = match std::fs::read_to_string(&out.stdout) {
        Ok(value) => value,
        Err(error) => {
            let retained = root.keep();
            bail!("NH1 stdout unreadable; retained {retained:?}: {error:#}");
        }
    };
    let stderr = match std::fs::read_to_string(&out.stderr) {
        Ok(value) => value,
        Err(error) => {
            let retained = root.keep();
            bail!("NH1 stderr unreadable; retained {retained:?}: {error:#}");
        }
    };
    let state_unchanged = std::env::current_dir()? == cwd
        && keys.iter().map(std::env::var_os).collect::<Vec<_>>() == env_before;
    if out.timed_out
        || !out.status.success()
        || !observed_live
        || !state_unchanged
        || stdout.len() > 262144
        || stderr.len() > 262144
    {
        let retained = root.keep();
        bail!("NH1 child case {case} failed, root retained {retained:?}: status={:?}, timed_out={} observed_live={observed_live} state_unchanged={state_unchanged}, stdout={stdout}, stderr={stderr}", out.status, out.timed_out);
    }
    println!(
        "NH1_CHILD case={case} status={:?} reaped=true stdout={stdout} stderr={stderr}",
        out.status
    );
    Ok(stdout)
}

#[test]
fn native_harness_create_response_id_receipt_refuses_name_replacement() {
    for case in ["response-id-control", "name-replacement-refusal"] {
        let output = nh1_parent_case(case).unwrap();
        assert!(output.contains(&format!("NATIVE_HARNESS_CASE id={case}")));
        println!("NATIVE_HARNESS_CASE id={case} child_reaped=true");
    }
    println!("NATIVE_HARNESS_CASE id=receipt-absence-refusal action_intercepted=true");
}

#[test]
fn native_harness_nh1_parent_state_isolation() {
    let output = nh1_outer_state_isolation().unwrap();
    assert!(output.contains("NH1_STATE_ISOLATED"));
    println!("NATIVE_HARNESS_CASE id=state-isolation child_reaped=true");
}

// The deliberately contaminated caller in the causal regression must be an
// owned process, not the ordinary parallel test runner.
fn nh1_outer_state_isolation() -> Result<String> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    let root = tempfile::tempdir()?;
    std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700))?;
    let path = root.path().canonicalize()?;
    let meta = std::fs::symlink_metadata(&path)?;
    anyhow::ensure!(
        meta.is_dir() && meta.uid() == unsafe { libc::geteuid() } && meta.mode() & 0o777 == 0o700,
        "outer NH1 root not privately owned"
    );
    let capture = path.join("capture");
    std::fs::create_dir(&capture)?;
    let mut command = Command::new(std::env::current_exe()?);
    command
        .arg("--exact")
        .arg(NH1_OUTER_SELECTOR)
        .arg("--nocapture")
        .current_dir(&path)
        .env_clear()
        .env("QUMA_NATIVE_HARNESS_NH1_OUTER_CASE", "state-isolation")
        .env("QUMA_NATIVE_HARNESS_NH1_OUTER_ROOT", &path)
        .env("HOME", &path)
        .env("TMPDIR", &path);
    let outcome = match run_owned_command(command, Instant::now() + SYNTHETIC_OPERATION, &capture) {
        Ok(outcome) => outcome,
        Err(error) => {
            let retained = root.keep();
            bail!("NH1 outer child cleanup uncertain; retained {retained:?}: {error:#}");
        }
    };
    let stdout = std::fs::read_to_string(&outcome.stdout);
    let stderr = std::fs::read_to_string(&outcome.stderr);
    let (stdout, stderr) = match (stdout, stderr) {
        (Ok(stdout), Ok(stderr)) => (stdout, stderr),
        (stdout, stderr) => {
            let retained = root.keep();
            bail!("NH1 outer captures unreadable; retained {retained:?}: stdout={stdout:?}, stderr={stderr:?}");
        }
    };
    if !outcome.reaped
        || outcome.timed_out
        || !outcome.status.success()
        || stdout.len() > 262144
        || stderr.len() > 262144
    {
        let retained = root.keep();
        bail!("NH1 outer child failed; retained {retained:?}: status={:?} timed_out={} reaped={} stdout={stdout} stderr={stderr}", outcome.status, outcome.timed_out, outcome.reaped);
    }
    println!(
        "NH1_OUTER status={:?} reaped=true stdout={stdout} stderr={stderr}",
        outcome.status
    );
    Ok(stdout)
}

#[test]
fn nh1_state_isolation_outer_entry() {
    use std::os::unix::fs::MetadataExt;

    let Ok(case) = std::env::var("QUMA_NATIVE_HARNESS_NH1_OUTER_CASE") else {
        return;
    };
    assert_eq!(case, "state-isolation", "invalid outer NH1 selector");
    let root =
        PathBuf::from(std::env::var_os("QUMA_NATIVE_HARNESS_NH1_OUTER_ROOT").expect("outer root"));
    let meta = std::fs::symlink_metadata(&root).expect("outer root metadata");
    assert!(
        root.is_absolute()
            && root.canonicalize().unwrap() == root
            && meta.is_dir()
            && meta.uid() == unsafe { libc::geteuid() }
            && meta.mode() & 0o777 == 0o700
            && std::env::current_dir().unwrap() == root,
        "invalid outer NH1 root"
    );
    let output = nh1_parent_case(&case).unwrap();
    assert!(output.contains("NH1_STATE_ISOLATED"));
    println!("NH1_OUTER_ENTRY leaf_reaped=true");
}

#[test]
fn native_harness_nh1_responder_panic_cleanup() {
    let output = nh1_parent_case("injected-panic").unwrap();
    assert!(output.contains("NH1_RESPONDER_JOINED_AFTER_PANIC"));
    println!("NATIVE_HARNESS_CASE id=injected-panic child_reaped=true");
}

#[test]
fn native_harness_nh1_responder_stalled_request_cleanup() {
    let output = nh1_parent_case("stalled-request").unwrap();
    assert!(output.contains("NH1_STALLED_REQUEST_JOINED"));
    println!("NATIVE_HARNESS_CASE id=stalled-request child_reaped=true");
}

#[test]
fn nh1_child_fixture_entry() {
    let Ok(case) = std::env::var("QUMA_NATIVE_HARNESS_NH1_CASE") else {
        return;
    };
    let root = std::env::var_os("QUMA_NATIVE_HARNESS_NH1_ROOT").expect("parent root");
    assert_eq!(std::env::current_dir().unwrap(), PathBuf::from(root));
    if case == "injected-panic" {
        let failure = std::panic::catch_unwind(|| nh1_legacy_fixture_case(&case));
        assert!(failure.is_err(), "injected setup panic was not observed");
        println!("NH1_PANIC_CAUGHT child_continued=true");
    } else {
        nh1_legacy_fixture_case(&case);
    }
}

fn nh1_legacy_fixture_case(case: &str) {
    use std::os::unix::{fs::MetadataExt, net::UnixListener};

    let original = "a".repeat(64);
    let replacement = "b".repeat(64);
    for (case, name_id) in [(
        case,
        if case == "name-replacement-refusal" {
            replacement.as_str()
        } else {
            original.as_str()
        },
    )] {
        let owned_root = std::env::current_dir().unwrap();
        let root = owned_root.as_path();
        let dirs = QumaDirs::from_root(root.join("installation"));
        for dir in [
            &dirs.headless_base,
            &dirs.headless_upper(1),
            &dirs.headless_work(1),
            &dirs.root.join("wine-prefix"),
        ] {
            std::fs::create_dir_all(dir).unwrap();
        }
        // This process was launched with a parent-owned private cwd.
        let socket = root.join("podman.sock");
        let listener = UnixListener::bind("podman.sock").unwrap();
        listener.set_nonblocking(true).unwrap();
        std::fs::write(root.join("private-ready"), b"private socket bound").unwrap();
        let handshake = Instant::now() + Duration::from_secs(1);
        while !root.join("parent-observed").exists() && Instant::now() < handshake {
            std::thread::sleep(Duration::from_millis(2));
        }
        assert!(
            root.join("parent-observed").exists(),
            "parent did not observe live child"
        );
        let meta = std::fs::symlink_metadata(&socket).unwrap();
        let generation = (meta.dev(), meta.ino());
        let wine = dirs.root.join("wine-prefix");
        let original_id = original.clone();
        let name_observation = name_id.to_owned();
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let provider_stop = stop.clone();
        let request_root = root.to_path_buf();
        let stalled = case == "stalled-request";
        let deadline = Instant::now() + Duration::from_millis(1200);
        let provider = std::thread::spawn(move || -> Result<Vec<String>> {
            let mut requests = Vec::new();
            while requests.len() < 4
                && Instant::now() < deadline
                && !provider_stop.load(std::sync::atomic::Ordering::Acquire)
            {
                let (mut stream, _) = match listener.accept() {
                    Ok(pair) => pair,
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(2));
                        continue;
                    }
                    Err(error) => return Err(error.into()),
                };
                if stalled {
                    std::fs::write(request_root.join("request-accepted"), b"active")?;
                }
                stream.set_read_timeout(Some(Duration::from_millis(40)))?;
                stream.set_write_timeout(Some(Duration::from_millis(40)))?;
                let mut request = Vec::new();
                let mut buffer = [0u8; 4096];
                let header_end = loop {
                    anyhow::ensure!(
                        Instant::now() < deadline
                            && !provider_stop.load(std::sync::atomic::Ordering::Acquire),
                        "fake header stopped"
                    );
                    let count = stream.read(&mut buffer)?;
                    anyhow::ensure!(
                        count > 0 && request.len() + count <= 65536,
                        "fake request incomplete"
                    );
                    request.extend_from_slice(&buffer[..count]);
                    if let Some(pos) = request.windows(4).position(|b| b == b"\r\n\r\n") {
                        break pos + 4;
                    }
                };
                let header = String::from_utf8_lossy(&request[..header_end]).into_owned();
                let length = header
                    .lines()
                    .find_map(|line| {
                        line.to_ascii_lowercase()
                            .strip_prefix("content-length:")
                            .and_then(|value| value.trim().parse::<usize>().ok())
                    })
                    .unwrap_or(0);
                anyhow::ensure!(length <= 65536, "fake request oversized");
                while request.len() < header_end + length {
                    anyhow::ensure!(
                        Instant::now() < deadline
                            && !provider_stop.load(std::sync::atomic::Ordering::Acquire),
                        "fake body stopped"
                    );
                    let count = stream.read(&mut buffer)?;
                    anyhow::ensure!(count > 0, "fake request body incomplete");
                    request.extend_from_slice(&buffer[..count]);
                }
                let line = header
                    .lines()
                    .next()
                    .context("fake request line")?
                    .to_owned();
                let (status, body) = if line.contains("/create?") {
                    (
                        "201 Created",
                        serde_json::json!({"Id": original_id, "Warnings": []}).to_string(),
                    )
                } else if line.contains("/json") {
                    let id = if line.contains("/fika-headless-1/json") {
                        &name_observation
                    } else {
                        &original_id
                    };
                    ("200 OK", serde_json::json!({
                        "Id": id, "Name": "/fika-headless-1",
                        "Config": {"Labels": {"managed-by":"quma", "quma.managed-by":"quartermaster-clients", "quma.client.index":"1"}},
                        "State": {"Status":"created", "Running":false, "Paused":false, "Restarting":false, "Pid":0},
                        "HostConfig": {"Binds": [format!("{}:/.wine:rw,Z,rprivate,rbind", wine.display())]},
                        "Mounts": [{"Type":"bind", "Source": wine, "Destination":"/.wine", "RW":true, "Propagation":"rprivate"}]
                    }).to_string())
                } else {
                    bail!("unexpected fake request: {line}");
                };
                anyhow::ensure!(Instant::now() < deadline, "fake response deadline");
                write!(stream, "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len())?;
                requests.push(line);
            }
            anyhow::ensure!(requests.len() == 4, "fake responder did not complete");
            Ok(requests)
        });
        let mut responder = Nh1Responder {
            handle: Some(provider),
            stop,
            deadline: deadline + Duration::from_millis(300),
        };
        if case == "injected-panic" {
            panic!("injected setup panic before responder join");
        }
        if case == "stalled-request" {
            let mut partial = std::os::unix::net::UnixStream::connect("podman.sock").unwrap();
            partial.write_all(b"GET /incomplete").unwrap();
            let canary = Instant::now() + Duration::from_secs(1);
            while !root.join("request-accepted").exists() && Instant::now() < canary {
                std::thread::sleep(Duration::from_millis(2));
            }
            assert!(
                root.join("request-accepted").exists(),
                "stalled request was not accepted"
            );
            let result = responder.finish(true);
            assert!(result.is_err(), "partial request must not complete");
            drop(partial);
            println!("NH1_STALLED_REQUEST_JOINED");
            return;
        }
        let endpoint = "unix://podman.sock";
        let xdg = root.join("xdg-runtime");
        std::fs::create_dir(&xdg).unwrap();
        let xdg_str = xdg.to_str().unwrap();
        let outcome = temp_env::with_vars(
            [
                ("DOCKER_HOST", Some(endpoint)),
                ("DOCKER_CONTEXT", None),
                ("CONTAINER_HOST", None),
                ("XDG_RUNTIME_DIR", Some(xdg_str)),
            ],
            || {
                let rt = tokio::runtime::Runtime::new().unwrap();
                rt.block_on(async {
                    let manager = ContainerManager::new(1)?;
                    let transition = crate::server_transition::TransitionGuard::try_acquire(&dirs)?;
                    let policy = Arc::new(super::PolicyOperationGuard::acquire(&dirs, 1)?);
                    let guard = super::PreparationGuard::from_held(&dirs, 1, transition, policy)?;
                    let opts = CreateContainerOpts {
                        name: "fika-headless-1".into(),
                        image: "fake:local".into(),
                        env: vec![],
                        volumes: vec![VolumeMount {
                            host_path: dirs.root.join("wine-prefix"),
                            container_path: "/.wine".into(),
                            read_only: false,
                            selinux: SelinuxLabel::Private,
                        }],
                        overlay_mounts: vec![OverlayMount {
                            lower_dir: dirs.headless_base.clone(),
                            upper_dir: dirs.headless_upper(1),
                            work_dir: dirs.headless_work(1),
                        }],
                        ports: vec![],
                        labels: vec![
                            ("quma.managed-by".into(), "quartermaster-clients".into()),
                            ("quma.client.index".into(), "1".into()),
                        ],
                        user: None,
                        healthcheck: None,
                        devices: vec![],
                        security_opt: vec![],
                        cpuset_cpus: None,
                        cpuset_mems: None,
                        network_mode: Some("none".into()),
                    };
                    let created = until_async(
                        Instant::now() + SYNTHETIC_OPERATION,
                        "synthetic create",
                        super::runtime::create_owned_client(
                            &manager,
                            &dirs,
                            1,
                            opts,
                            guard.clone(),
                        ),
                    )
                    .await?;
                    let bound_id = created.created_container_id().to_owned();
                    let observation = until_async(
                        Instant::now() + SYNTHETIC_OPERATION,
                        "synthetic receipt",
                        publish_created_receipt(&manager, &created, root, generation, case),
                    )
                    .await;
                    Ok::<_, anyhow::Error>((bound_id, observation))
                })
            },
        );
        let requests = responder.finish(false).unwrap();

        assert!(requests[0].contains("/create?"));
        assert!(requests[1].contains(&format!("/{original}/json")));
        assert!(requests[2].contains(&format!("/{original}/json")));
        assert!(requests[3].contains("/fika-headless-1/json"));
        let (bound_id, observed) = outcome.unwrap();
        assert_eq!(bound_id, original);
        let receipt: serde_json::Value =
            serde_json::from_slice(&std::fs::read(root.join("created-container.json")).unwrap())
                .unwrap();
        assert_eq!(
            receipt["id"], original,
            "later name observation adopted as cleanup authority"
        );
        if case != "name-replacement-refusal" {
            assert_eq!(observed.unwrap().id.as_deref(), Some(original.as_str()));
            println!("NATIVE_HARNESS_CASE id=response-id-control fake_joined=true");
        } else {
            assert!(observed.unwrap_err().to_string().contains("changed"));
            assert_eq!(requests.len(), 4);
            println!("NATIVE_HARNESS_CASE id=name-replacement-refusal action_intercepted=true fake_joined=true");
        }
        // A missing receipt refuses before any connector or deletion is constructed.
        assert!(
            cleanup_created_container(&root.join("missing-receipt"), case, Some(generation))
                .unwrap_err()
                .to_string()
                .contains("created ID receipt missing")
        );
        println!("NATIVE_HARNESS_CASE id=receipt-absence-refusal action_intercepted=true");
        if case == "state-isolation" {
            println!("NH1_STATE_ISOLATED");
        }
    }
}
