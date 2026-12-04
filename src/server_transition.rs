//! Installation-scoped exclusion for server lifecycle and update application.
use std::fs::{File, OpenOptions};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::PathBuf;
use std::sync::Arc;

use crate::{config::Config, container::ContainerManager, dirs::QumaDirs};
use anyhow::{bail, Context, Result};

type Svm = Arc<parking_lot::RwLock<Option<crate::svm::SvmManager>>>;

/// An unmanaged runtime must be explicitly unmounted before update preparation.
#[derive(Debug)]
pub(crate) struct UnmanagedMountedRuntime;

impl std::fmt::Display for UnmanagedMountedRuntime {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(
            "unmanaged runtime is mounted; stop the server and explicitly unmount it before updating",
        )
    }
}

impl std::error::Error for UnmanagedMountedRuntime {}

#[derive(Debug)]
pub struct TransitionGuard {
    root: PathBuf,
    root_dir: File,
    file: File,
}

impl Drop for TransitionGuard {
    fn drop(&mut self) {
        // Closing alone can leave flock held by a descriptor inherited during fork.
        let _ = self.file.unlock();
    }
}

impl TransitionGuard {
    pub fn try_acquire(dirs: &QumaDirs) -> Result<Arc<Self>> {
        let root = dirs
            .root
            .canonicalize()
            .context("cannot resolve installation root")?;
        let root_dir = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(&root)?;
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(root.join(".quma-server-transition.lock"))?;
        validate_lock_metadata(&file.metadata()?)?;
        file.try_lock().context(
            "server operation busy; retry after the current update or lifecycle operation finishes",
        )?;
        let guard = Arc::new(Self {
            root,
            root_dir,
            file,
        });
        guard.validate(dirs)?;
        Ok(guard)
    }

    pub fn validate(&self, dirs: &QumaDirs) -> Result<()> {
        if self.root != dirs.root.canonicalize()? {
            bail!("transition guard belongs to another installation");
        }
        let held_root = self.root_dir.metadata()?;
        let named_root = std::fs::metadata(&self.root)?;
        if held_root.dev() != named_root.dev() || held_root.ino() != named_root.ino() {
            bail!("installation root was replaced");
        }
        let held = self.file.metadata()?;
        let named = std::fs::symlink_metadata(self.root.join(".quma-server-transition.lock"))?;
        if !named.is_file()
            || held.dev() != named.dev()
            || held.ino() != named.ino()
            || held.nlink() != 1
        {
            bail!("server transition lock was replaced");
        }
        Ok(())
    }
}

fn validate_lock_metadata(meta: &std::fs::Metadata) -> Result<()> {
    // SAFETY: geteuid has no arguments or memory preconditions.
    let uid = unsafe { libc::geteuid() };
    if !meta.is_file() || meta.uid() != uid || meta.mode() & 0o077 != 0 || meta.nlink() != 1 {
        bail!("unsafe server transition lock: expected private regular file owned by current user");
    }
    Ok(())
}

/// Stopped/unmounted server-runtime preparation only. Ordinary lifecycle and
/// private edits use this narrower proof; shared writers need PreparedPublication.
#[derive(Clone)]
pub struct PreparedUpdate {
    guard: Arc<TransitionGuard>,
    svm: Option<Svm>,
    requires_client_inspection: bool,
}

impl PreparedUpdate {
    pub fn validate(&self, dirs: &QumaDirs) -> Result<()> {
        self.guard.validate(dirs)
    }

    pub(crate) fn svm(&self) -> Option<&Svm> {
        self.svm.as_ref()
    }
}

/// Stopped/unmounted shared-publication authority, separate from ordinary server
/// lifecycle. Retains installation -> complete ascending client leases and actual
/// inspected consumer identities; path preflight refuses unknown private shadows.
#[derive(Clone)]
pub struct PreparedPublication {
    prepared: PreparedUpdate,
    guards: Vec<Arc<crate::headless::exclusions::PolicyOperationGuard>>,
    consumers: Vec<(u32, crate::headless::exclusions::runtime::StoppedClient)>,
}

impl PreparedPublication {
    pub fn validate(&self, dirs: &QumaDirs) -> Result<()> {
        self.prepared.validate(dirs)?;
        validate_publication_guards(dirs, self.guards())?;
        for (index, consumer) in &self.consumers {
            consumer.validate_backing(dirs, *index)?;
            crate::headless::exclusions::runtime::refuse_busy(dirs, *index)?;
        }
        Ok(())
    }

    pub fn guards(&self) -> &[Arc<crate::headless::exclusions::PolicyOperationGuard>] {
        &self.guards
    }

    pub(crate) fn prepared_update(&self) -> &PreparedUpdate {
        &self.prepared
    }

    pub(crate) fn svm(&self) -> Option<&Svm> {
        self.prepared.svm()
    }

    /// Unknown private copies are never inferred to be managed from names/bytes.
    /// Refuse before publication rather than silently leaving stale copied-up data.
    pub(crate) fn validate_paths<'a>(
        &self,
        dirs: &QumaDirs,
        paths: impl IntoIterator<Item = &'a str>,
    ) -> Result<()> {
        self.validate(dirs)?;
        let paths = paths.into_iter().collect::<Vec<_>>();
        for (index, _) in &self.consumers {
            let upper = crate::spt::scoped::ScopedDir::open(&dirs.headless_upper(*index))?;
            for path in &paths {
                let relative = crate::spt::scoped::relative_path(path)?;
                upper.require_unaliased_directories(&relative)?;
                match upper.read_overlay_file(&relative) {
                    Ok(Some(_)) => bail!("private headless client {index} shadows publication {path}; publication refused before mutation"),
                    Ok(None) => (),
                    Err(error) if error.downcast_ref::<std::io::Error>().is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound) => (),
                    Err(error) => return Err(error),
                }
            }
        }
        Ok(())
    }
}

fn validate_publication_guards(
    dirs: &QumaDirs,
    guards: &[Arc<crate::headless::exclusions::PolicyOperationGuard>],
) -> Result<()> {
    if guards.len() != crate::config::MAX_HEADLESS_CLIENTS as usize {
        bail!("incomplete publication consumer guard set");
    }
    for (offset, guard) in guards.iter().enumerate() {
        guard.validate(dirs, (offset + 1) as u32)?;
    }
    Ok(())
}

pub async fn prepare_publication(
    prepared: PreparedUpdate,
    dirs: &QumaDirs,
    manager: Option<&ContainerManager>,
) -> Result<PreparedPublication> {
    let owned = dirs.clone();
    let retained = prepared.clone();
    let guards = tokio::task::spawn_blocking(move || {
        retained.validate(&owned)?;
        crate::headless::exclusions::lifecycle::acquire_all(&owned)
    })
    .await??;
    prepare_publication_with_guards(prepared, dirs, manager, guards).await
}

/// Reuse the caller's complete ascending guard set without recursive acquisition.
/// Never stops consumers: active/unknown inspection or failed safe unmount refuses.
pub async fn prepare_publication_with_guards(
    prepared: PreparedUpdate,
    dirs: &QumaDirs,
    manager: Option<&ContainerManager>,
    guards: Vec<Arc<crate::headless::exclusions::PolicyOperationGuard>>,
) -> Result<PreparedPublication> {
    prepared.validate(dirs)?;
    validate_publication_guards(dirs, &guards)?;
    if manager.is_none() && prepared.requires_client_inspection {
        bail!("Podman inspection unavailable for configured managed headless clients; publication refused");
    }
    let consumers =
        crate::headless::exclusions::runtime::inspect_publication_consumers(dirs, manager).await?;
    let publication = PreparedPublication {
        prepared,
        guards,
        consumers,
    };
    let held = publication.clone();
    let owned = dirs.clone();
    tokio::task::spawn_blocking(move || {
        held.prepared.validate(&owned)?;
        validate_publication_guards(&owned, &held.guards)?;
        for (index, consumer) in &held.consumers {
            consumer.validate_backing(&owned, *index)?;
            owned
                .headless_overlay_mount(*index)
                .unmount()
                .context("failed to unmount stopped headless runtime; publication not applied")?;
        }
        held.validate(&owned)
    })
    .await??;
    let after =
        crate::headless::exclusions::runtime::inspect_publication_consumers(dirs, manager).await?;
    if after != publication.consumers {
        bail!("headless consumers changed during publication preparation");
    }
    publication.validate(dirs)?;
    Ok(publication)
}

/// Acquire outside synchronous SVM/DB guards, without blocking the async executor.
pub async fn acquire(dirs: &QumaDirs) -> Result<Arc<TransitionGuard>> {
    let dirs = dirs.clone();
    tokio::task::spawn_blocking(move || TransitionGuard::try_acquire(&dirs)).await?
}

pub async fn prepare_update(
    guard: Arc<TransitionGuard>,
    config: &Config,
    dirs: &QumaDirs,
    container_mgr: Option<&ContainerManager>,
    svm: Option<Svm>,
) -> Result<PreparedUpdate> {
    guard.validate(dirs)?;
    let managed = config.server_container.is_some();
    let running = if let Some(container) = &config.server_container {
        let mgr =
            container_mgr.context("Podman socket not available — cannot inspect managed server")?;
        let info = mgr
            .docker()
            .inspect_container(
                container,
                None::<bollard::query_parameters::InspectContainerOptions>,
            )
            .await
            .context("cannot inspect managed server before update")?;
        let state = info.state.context("managed server state is unknown")?;
        match state.status.as_ref().map(|s| s.as_ref()) {
            Some("exited" | "created" | "dead") if state.running != Some(true) => false,
            Some("running" | "paused" | "restarting" | "removing") => true,
            _ => bail!("managed server state is unknown; refusing update"),
        }
    } else {
        crate::server_detect::is_server_running(config, dirs, container_mgr).await?
    };
    let mut prepared = prepare_stopped(
        guard,
        dirs,
        managed,
        running,
        svm,
        |dirs| Ok(!dirs.is_legacy() && dirs.spt_overlay().is_mounted()?),
        |dirs| dirs.spt_overlay().unmount(),
    )
    .await?;
    prepared.requires_client_inspection = config
        .headless
        .as_ref()
        .is_some_and(|headless| headless.client_count() > 0);
    Ok(prepared)
}

async fn prepare_stopped(
    guard: Arc<TransitionGuard>,
    dirs: &QumaDirs,
    managed: bool,
    running: bool,
    svm: Option<Svm>,
    mounted: impl FnOnce(&QumaDirs) -> Result<bool> + Send + 'static,
    unmount: impl FnOnce(&QumaDirs) -> Result<()> + Send + 'static,
) -> Result<PreparedUpdate> {
    guard.validate(dirs)?;
    if running {
        bail!("server is running; stop it or queue the update before applying");
    }
    let dirs = dirs.clone();
    let prepared = PreparedUpdate {
        guard,
        svm,
        requires_client_inspection: false,
    };
    tokio::task::spawn_blocking(move || {
        prepared.validate(&dirs)?;
        let _svm = prepared.svm.as_ref().map(|s| s.write());
        if mounted(&dirs)? {
            if !managed {
                bail!(UnmanagedMountedRuntime);
            }
            unmount(&dirs)
                .context("failed to unmount stopped server runtime; update not applied")?;
        }
        drop(_svm);
        Ok(prepared)
    })
    .await?
}

/// Mount only after stopped-state preparation, retaining ownership through container Start.
pub async fn start_prepared(
    prepared: PreparedUpdate,
    dirs: &QumaDirs,
    mgr: &ContainerManager,
    container: &str,
) -> Result<()> {
    start_prepared_inner(
        prepared,
        dirs,
        |dirs| {
            if !dirs.is_legacy() {
                crate::overlay::check_prerequisites()?;
                dirs.spt_overlay().mount()?;
            }
            Ok(())
        },
        {
            let mgr = mgr.clone();
            let container = container.to_owned();
            async move { mgr.start(&container).await }
        },
    )
    .await
}

async fn start_prepared_inner(
    prepared: PreparedUpdate,
    dirs: &QumaDirs,
    mount: impl FnOnce(&QumaDirs) -> Result<()> + Send + 'static,
    start: impl std::future::Future<Output = Result<()>> + Send + 'static,
) -> Result<()> {
    prepared.validate(dirs)?;
    let ownership = prepared.clone();
    let mount_dirs = dirs.clone();
    tokio::task::spawn_blocking(move || {
        ownership.validate(&mount_dirs)?;
        let _svm = ownership.svm().map(|s| s.write());
        mount(&mount_dirs)
    })
    .await??;
    // Preparation never detaches a late Start. Once committed, native Start
    // retains installation ownership until its RPC completes, even on cancellation.
    let dirs = dirs.clone();
    tokio::spawn(async move {
        prepared.validate(&dirs)?;
        let result = start.await;
        drop(prepared);
        result
    })
    .await?
}

#[cfg(test)]
pub(crate) async fn test_prepare_stopped(
    guard: Arc<TransitionGuard>,
    dirs: &QumaDirs,
    managed: bool,
    running: bool,
    mounted: bool,
    unmount: impl FnOnce(&QumaDirs) -> Result<()> + Send + 'static,
) -> Result<PreparedUpdate> {
    prepare_stopped(
        guard,
        dirs,
        managed,
        running,
        None,
        move |_| Ok(mounted),
        unmount,
    )
    .await
}

#[cfg(test)]
pub(crate) fn test_publication(dirs: &QumaDirs) -> PreparedPublication {
    std::thread::scope(|scope| {
        scope
            .spawn(|| {
                tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap()
                    .block_on(async {
                        let guard = acquire(dirs).await.unwrap();
                        let prepared = test_prepare_stopped(
                            guard,
                            dirs,
                            false,
                            false,
                            !dirs.is_legacy() && dirs.spt_overlay().is_mounted().unwrap(),
                            |dirs| dirs.spt_overlay().unmount(),
                        )
                        .await
                        .unwrap();
                        prepare_publication(prepared, dirs, None).await.unwrap()
                    })
            })
            .join()
            .unwrap()
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
pub(crate) fn test_publication_with_consumer(dirs: &QumaDirs) -> PreparedPublication {
    let mut prepared = test_publication(dirs);
    let stopped = crate::headless::exclusions::runtime::test_stopped_consumer(dirs, 1);
    prepared.consumers.push((1, stopped));
    prepared.validate(dirs).unwrap();
    prepared
}

#[cfg(test)]
pub(crate) fn test_prepared(dirs: &QumaDirs) -> PreparedUpdate {
    let guard = TransitionGuard::try_acquire(dirs).unwrap();
    tokio::runtime::Runtime::new()
        .unwrap()
        .block_on(prepare_stopped(
            guard,
            dirs,
            false,
            false,
            None,
            |dirs| Ok(!dirs.is_legacy() && dirs.spt_overlay().is_mounted()?),
            |dirs| dirs.spt_overlay().unmount(),
        ))
        .unwrap()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{symlink, PermissionsExt};

    async fn stopped_proof(dirs: &QumaDirs) -> PreparedUpdate {
        test_prepare_stopped(
            TransitionGuard::try_acquire(dirs).unwrap(),
            dirs,
            false,
            false,
            false,
            |_| Ok(()),
        )
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn publication_without_headless_or_socket_preserves_unmanaged_compatibility() {
        let root = tempfile::tempdir().unwrap();
        let dirs = QumaDirs::from_root(root.path().into());
        let publication = prepare_publication(stopped_proof(&dirs).await, &dirs, None)
            .await
            .unwrap();
        publication.validate(&dirs).unwrap();
        assert_eq!(
            publication.guards().len(),
            crate::config::MAX_HEADLESS_CLIENTS as usize
        );
    }

    #[tokio::test]
    async fn publication_unknown_footprint_without_inspection_refuses_before_writes() {
        let root = tempfile::tempdir().unwrap();
        let dirs = QumaDirs::from_root(root.path().into());
        std::fs::create_dir_all(dirs.headless_overlay(1)).unwrap();
        std::fs::create_dir_all(dirs.mod_overlay()).unwrap();
        let sentinel = dirs.mod_overlay().join("publication");
        std::fs::write(&sentinel, b"original").unwrap();
        let result = prepare_publication(stopped_proof(&dirs).await, &dirs, None).await;
        assert!(result.is_err());
        assert_eq!(std::fs::read(sentinel).unwrap(), b"original");
    }

    #[tokio::test]
    async fn publication_held_peer_guard_refuses_and_reuses_complete_owned_set() {
        let root = tempfile::tempdir().unwrap();
        let dirs = QumaDirs::from_root(root.path().into());
        let prepared = stopped_proof(&dirs).await;
        let peer = crate::headless::exclusions::lifecycle::acquire(&dirs, 2).unwrap();
        assert!(prepare_publication(prepared.clone(), &dirs, None)
            .await
            .is_err());
        drop(peer);
        let guards = crate::headless::exclusions::lifecycle::acquire_all(&dirs).unwrap();
        assert!(prepare_publication_with_guards(
            prepared.clone(),
            &dirs,
            None,
            guards[..1].to_vec()
        )
        .await
        .is_err());
        let publication = prepare_publication_with_guards(prepared, &dirs, None, guards.clone())
            .await
            .unwrap();
        assert!(Arc::ptr_eq(&publication.guards()[1], &guards[1]));
        publication.validate(&dirs).unwrap();
    }

    #[tokio::test]
    async fn runtime_update_stopped_mounted_then_start_uses_new_bytes() {
        use crate::{db::Database, ops};
        let root = tempfile::tempdir().unwrap();
        let dirs = QumaDirs::from_root(root.path().into());
        std::fs::create_dir_all(dirs.spt_server.join("SPT")).unwrap();
        std::fs::write(dirs.spt_server.join("SPT/SPT.Server.exe"), b"").unwrap();
        let lower = dirs
            .mod_overlay()
            .join("SPT/user/mods/TestMod/package.json");
        std::fs::create_dir_all(lower.parent().unwrap()).unwrap();
        std::fs::write(&lower, b"old").unwrap();
        let runtime = root.path().join("simulated-runtime");
        std::fs::write(&runtime, b"old").unwrap();
        let db = Arc::new(parking_lot::Mutex::new(Database::open_in_memory().unwrap()));
        let id = db
            .lock()
            .insert_mod(
                Some(100),
                Some(200),
                "TestMod",
                None,
                "1",
                "forge",
                None,
                None,
            )
            .unwrap();
        db.lock()
            .insert_file(
                id,
                "SPT/user/mods/TestMod/package.json",
                Some("old"),
                Some(3),
            )
            .unwrap();
        let events = Arc::new(parking_lot::Mutex::new(vec!["inspect_stopped"]));
        let guard = TransitionGuard::try_acquire(&dirs).unwrap();
        let unmount_runtime = runtime.clone();
        let old_lower = lower.clone();
        let observed = events.clone();
        let prepared = prepare_stopped(
            guard,
            &dirs,
            true,
            false,
            None,
            |_| Ok(true),
            move |_| {
                assert_eq!(std::fs::read(&old_lower)?, b"old");
                std::fs::remove_file(unmount_runtime)?;
                observed.lock().push("unmount");
                Ok(())
            },
        )
        .await
        .unwrap();
        let staging = ops::staging_tempdir(&dirs).unwrap();
        let path = "SPT/user/mods/TestMod/package.json";
        std::fs::create_dir_all(staging.path().join("SPT/user/mods/TestMod")).unwrap();
        std::fs::write(staging.path().join(path), b"new").unwrap();
        ops::apply_mod_update(
            prepare_publication(prepared.clone(), &dirs, None)
                .await
                .unwrap(),
            db.clone(),
            dirs.clone(),
            Config::default(),
            staging.path().into(),
            vec![crate::spt::mods::ExtractedFile {
                path: path.into(),
                hash: "new-hash".into(),
                size: 3,
            }],
            id,
            201,
            "2".into(),
        )
        .await
        .unwrap();
        assert!(!runtime.exists(), "update must leave the runtime unmounted");
        assert_eq!(std::fs::read(&lower).unwrap(), b"new");
        assert_eq!(db.lock().get_mod(id).unwrap().unwrap().version, "2");
        assert!(db.lock().list_pending_updates().unwrap().is_empty());
        let mount_events = events.clone();
        let start_events = events.clone();
        let mounted = runtime.clone();
        start_prepared_inner(
            prepared,
            &dirs,
            move |_| {
                mount_events.lock().push("mount");
                std::fs::copy(lower, mounted)?;
                Ok(())
            },
            async move {
                start_events.lock().push("container_start");
                Ok(())
            },
        )
        .await
        .unwrap();
        assert_eq!(std::fs::read(runtime).unwrap(), b"new");
        assert_eq!(
            *events.lock(),
            ["inspect_stopped", "unmount", "mount", "container_start"]
        );
    }

    #[tokio::test]
    async fn committed_server_start_retains_lease_after_cancellation() {
        let root = tempfile::tempdir().unwrap();
        let dirs = QumaDirs::from_root(root.path().into());
        let prepared = stopped_proof(&dirs).await;
        let entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let finished = Arc::new(tokio::sync::Notify::new());
        let start_entered = entered.clone();
        let start_release = release.clone();
        let start_finished = finished.clone();
        let mut operation = Box::pin(start_prepared_inner(
            prepared,
            &dirs,
            |_| Ok(()),
            async move {
                start_entered.notify_one();
                start_release.notified().await;
                start_finished.notify_one();
                Ok(())
            },
        ));
        tokio::select! {
            _ = entered.notified() => (),
            result = &mut operation => panic!("Start ended before cancellation boundary: {result:?}"),
        }
        drop(operation);
        let retained = TransitionGuard::try_acquire(&dirs).is_err();
        release.notify_one();
        assert!(
            retained,
            "committed server Start lost installation lease after caller cancellation"
        );
        tokio::time::timeout(std::time::Duration::from_secs(2), finished.notified())
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn cancelled_server_mount_cannot_detach_a_late_start() {
        let root = tempfile::tempdir().unwrap();
        let dirs = QumaDirs::from_root(root.path().into());
        let prepared = stopped_proof(&dirs).await;
        let entered = Arc::new(tokio::sync::Notify::new());
        let mount_entered = entered.clone();
        let (release, wait) = std::sync::mpsc::channel();
        let started = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let start_observed = started.clone();
        let mut operation = Box::pin(start_prepared_inner(
            prepared,
            &dirs,
            move |_| {
                mount_entered.notify_one();
                wait.recv().unwrap();
                Ok(())
            },
            async move {
                start_observed.store(true, std::sync::atomic::Ordering::SeqCst);
                Ok(())
            },
        ));
        tokio::select! {
            _ = entered.notified() => (),
            result = &mut operation => panic!("mount ended before cancellation boundary: {result:?}"),
        }
        drop(operation);
        let retained = TransitionGuard::try_acquire(&dirs).is_err();
        release.send(()).unwrap();
        assert!(
            retained,
            "blocking mount lost installation lease after caller cancellation"
        );
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            loop {
                if let Ok(guard) = TransitionGuard::try_acquire(&dirs) {
                    drop(guard);
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert!(
            !started.load(std::sync::atomic::Ordering::SeqCst),
            "cancelled preparation detached a late Start"
        );
    }

    #[test]
    fn runtime_update_lock_identity_and_lifetime() {
        let root = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        let dirs = QumaDirs::from_root(root.path().into());
        let guard = TransitionGuard::try_acquire(&dirs).unwrap();
        assert!(TransitionGuard::try_acquire(&dirs).is_err());
        let alias = other.path().join("alias");
        symlink(root.path(), &alias).unwrap();
        let aliased = QumaDirs::from_root(alias);
        guard.validate(&aliased).unwrap();
        assert!(TransitionGuard::try_acquire(&aliased).is_err());
        let foreign = QumaDirs::from_root(other.path().into());
        assert!(guard.validate(&foreign).is_err());
        let independent = TransitionGuard::try_acquire(&foreign).unwrap();
        drop(independent);
        drop(guard);
        TransitionGuard::try_acquire(&dirs).unwrap();
    }

    #[test]
    fn runtime_update_foreign_owner_metadata_is_rejected() {
        // Read metadata only: do not open/read another process's environment.
        // This isolates the owner check from mode/nonregular-file rejection.
        let root = tempfile::tempdir().unwrap();
        let private = root.path().join("foreign");
        let owner = unsafe { libc::geteuid() };
        let path = if owner == 0 {
            std::fs::write(&private, b"untouched").unwrap();
            std::fs::set_permissions(&private, std::fs::Permissions::from_mode(0o600)).unwrap();
            assert!(std::process::Command::new("chown")
                .arg("1")
                .arg(&private)
                .status()
                .unwrap()
                .success());
            private
        } else {
            std::path::PathBuf::from("/proc/1/environ")
        };
        let before = std::fs::metadata(&path).unwrap();
        assert!(before.is_file());
        assert_eq!(before.mode() & 0o077, 0);
        assert_eq!(before.nlink(), 1);
        assert_ne!(before.uid(), owner);
        assert!(validate_lock_metadata(&before).is_err());
        let after = std::fs::metadata(path).unwrap();
        assert_eq!(
            (before.uid(), before.mode(), before.ino()),
            (after.uid(), after.mode(), after.ino())
        );
    }

    #[test]
    fn runtime_update_drop_unlocks_even_if_helper_inherits_descriptor() {
        let root = tempfile::tempdir().unwrap();
        let dirs = QumaDirs::from_root(root.path().into());
        let guard = TransitionGuard::try_acquire(&dirs).unwrap();
        // fork/exec helpers temporarily inherit the same open-file description.
        let inherited = guard.file.try_clone().unwrap();
        drop(guard);
        let reacquired = TransitionGuard::try_acquire(&dirs).expect(
            "guard release must explicitly unlock, not wait for unrelated inherited descriptors",
        );
        drop(inherited);
        drop(reacquired);
    }

    #[test]
    fn runtime_update_guard_refuses_replaced_installation_root() {
        let outer = tempfile::tempdir().unwrap();
        let root = outer.path().join("installation");
        let retired = outer.path().join("retired");
        std::fs::create_dir(&root).unwrap();
        let dirs = QumaDirs::from_root(root.clone());
        let guard = TransitionGuard::try_acquire(&dirs).unwrap();
        std::fs::rename(&root, &retired).unwrap();
        std::fs::create_dir(&root).unwrap();
        std::fs::rename(
            retired.join(".quma-server-transition.lock"),
            root.join(".quma-server-transition.lock"),
        )
        .unwrap();
        assert!(
            guard.validate(&dirs).is_err(),
            "the same lock inode must not authorize a replacement installation"
        );
    }

    #[test]
    fn runtime_update_lock_child() {
        if let Some(root) = std::env::var_os("QUMA_TRANSITION_TEST_ROOT") {
            let dirs = QumaDirs::from_root(root.into());
            assert!(TransitionGuard::try_acquire(&dirs).is_err());
        }
    }

    #[test]
    fn runtime_update_cross_process_contention() {
        let root = tempfile::tempdir().unwrap();
        let dirs = QumaDirs::from_root(root.path().into());
        let _guard = TransitionGuard::try_acquire(&dirs).unwrap();
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "server_transition::tests::runtime_update_lock_child",
                "--nocapture",
            ])
            .env("QUMA_TRANSITION_TEST_ROOT", root.path())
            .status()
            .unwrap();
        assert!(status.success());
    }

    #[tokio::test]
    async fn runtime_update_running_and_unmanaged_mounted_refuse_without_unmount() {
        for (managed, running) in [(true, true), (false, false)] {
            let root = tempfile::tempdir().unwrap();
            let dirs = QumaDirs::from_root(root.path().into());
            let guard = TransitionGuard::try_acquire(&dirs).unwrap();
            let result = prepare_stopped(
                guard,
                &dirs,
                managed,
                running,
                None,
                |_| Ok(true),
                |_| panic!("unsafe automatic unmount"),
            )
            .await;
            assert!(result.is_err());
            let error = result.err().unwrap();
            assert_eq!(
                error.downcast_ref::<UnmanagedMountedRuntime>().is_some(),
                !managed && !running,
            );
            TransitionGuard::try_acquire(&dirs).unwrap();
        }
    }

    #[tokio::test]
    async fn runtime_update_unmount_failure_does_not_start_or_replace() {
        let root = tempfile::tempdir().unwrap();
        let dirs = QumaDirs::from_root(root.path().into());
        let lower = root.path().join("lower");
        std::fs::write(&lower, b"old").unwrap();
        let guard = TransitionGuard::try_acquire(&dirs).unwrap();
        let result = prepare_stopped(
            guard,
            &dirs,
            true,
            false,
            None,
            |_| Ok(true),
            |_| bail!("injected unmount failure"),
        )
        .await;
        assert!(result.is_err());
        assert_eq!(std::fs::read(lower).unwrap(), b"old");
        TransitionGuard::try_acquire(&dirs).unwrap();
    }

    #[tokio::test]
    async fn svm_write_excludes_update_unmount() {
        let root = tempfile::tempdir().unwrap();
        let dirs = QumaDirs::from_root(root.path().into());
        let svm = Arc::new(parking_lot::RwLock::new(None));
        let observed_svm = svm.clone();
        let observed_dirs = dirs.clone();
        let prepared = prepare_stopped(
            TransitionGuard::try_acquire(&dirs).unwrap(),
            &dirs,
            true,
            false,
            Some(svm.clone()),
            |_| Ok(true),
            move |_| {
                assert!(TransitionGuard::try_acquire(&observed_dirs).is_err());
                assert!(
                    observed_svm.try_write().is_none(),
                    "unmount must hold existing SVM exclusion"
                );
                Ok(())
            },
        )
        .await
        .unwrap();
        // Refresh runs after preparation returns, not while its write guard is live.
        assert!(svm.try_write().is_some());
        drop(prepared);
    }

    #[tokio::test]
    async fn runtime_update_foreign_capability_refuses_before_archive_or_backup() {
        let root = tempfile::tempdir().unwrap();
        let foreign = tempfile::tempdir().unwrap();
        let dirs = QumaDirs::from_legacy(root.path().into());
        let foreign_dirs = QumaDirs::from_legacy(foreign.path().into());
        let prepared = prepare_stopped(
            TransitionGuard::try_acquire(&dirs).unwrap(),
            &dirs,
            false,
            false,
            None,
            |_| Ok(false),
            |_| unreachable!(),
        )
        .await
        .unwrap();
        let prepared = prepare_publication(prepared, &dirs, None).await.unwrap();
        let db = crate::db::Database::open_in_memory().unwrap();
        let result = crate::ops::update_mod_from_archive(
            &prepared,
            &db,
            &foreign_dirs,
            &Config::default(),
            1,
            Some(1),
            "2",
            &foreign.path().join("missing.zip"),
            None,
        );
        assert!(format!("{:#}", result.unwrap_err()).contains("another installation"));
        assert!(!foreign_dirs.staging_dir().exists());
    }

    #[tokio::test]
    async fn runtime_update_cancelled_waiter_keeps_lock_until_blocking_mount_finishes() {
        let root = tempfile::tempdir().unwrap();
        let dirs = QumaDirs::from_legacy(root.path().into());
        let prepared = prepare_stopped(
            TransitionGuard::try_acquire(&dirs).unwrap(),
            &dirs,
            false,
            false,
            None,
            |_| Ok(false),
            |_| unreachable!(),
        )
        .await
        .unwrap();
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let (finished_tx, finished_rx) = tokio::sync::oneshot::channel();
        let worker_dirs = dirs.clone();
        let waiter = tokio::spawn(async move {
            start_prepared_inner(
                prepared,
                &worker_dirs,
                move |_| {
                    entered_tx.send(()).unwrap();
                    release_rx
                        .recv_timeout(std::time::Duration::from_secs(5))
                        .unwrap();
                    finished_tx.send(()).unwrap();
                    Ok(())
                },
                async { panic!("cancelled lifecycle must not start container") },
            )
            .await
        });
        tokio::time::timeout(std::time::Duration::from_secs(5), entered_rx)
            .await
            .unwrap()
            .unwrap();
        waiter.abort();
        assert!(waiter.await.unwrap_err().is_cancelled());
        assert!(
            TransitionGuard::try_acquire(&dirs).is_err(),
            "blocking filesystem job still owns transition"
        );
        release_tx.send(()).unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(5), finished_rx)
            .await
            .unwrap()
            .unwrap();
    }

    #[test]
    fn runtime_update_refuses_unsafe_lock_objects_without_changing_them() {
        for kind in ["symlink", "directory", "fifo", "mode"] {
            let root = tempfile::tempdir().unwrap();
            let dirs = QumaDirs::from_root(root.path().into());
            let lock = root.path().join(".quma-server-transition.lock");
            let victim = root.path().join("victim");
            std::fs::write(&victim, b"untouched").unwrap();
            match kind {
                "symlink" => symlink(&victim, &lock).unwrap(),
                "directory" => std::fs::create_dir(&lock).unwrap(),
                "fifo" => {
                    assert!(std::process::Command::new("mkfifo")
                        .arg(&lock)
                        .status()
                        .unwrap()
                        .success());
                }
                _ => {
                    std::fs::write(&lock, b"lock").unwrap();
                    std::fs::set_permissions(&lock, std::fs::Permissions::from_mode(0o666))
                        .unwrap();
                }
            }
            assert!(TransitionGuard::try_acquire(&dirs).is_err(), "{kind}");
            assert_eq!(std::fs::read(&victim).unwrap(), b"untouched");
            if kind == "mode" {
                assert_eq!(std::fs::read(lock).unwrap(), b"lock");
            }
        }
    }
}
