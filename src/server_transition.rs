//! Installation-scoped exclusion for server lifecycle and update application.
use std::fs::{File, OpenOptions};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::PathBuf;
use std::sync::Arc;

use crate::{config::Config, container::ContainerManager, dirs::QumaDirs};
use anyhow::{bail, Context, Result};

type Svm = Arc<parking_lot::RwLock<Option<crate::svm::SvmManager>>>;

pub(crate) const RESTORE_RECOVERY_FILE: &str = ".quma-restore-recovery.json";

pub(crate) fn restore_recovery_pending(dirs: &QumaDirs) -> bool {
    // A corrupt file, symlink, directory or unreadable record is still a hold.
    !matches!(
        std::fs::symlink_metadata(dirs.root.join(RESTORE_RECOVERY_FILE)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound
    )
}

pub(crate) fn require_no_restore_recovery(dirs: &QumaDirs) -> Result<()> {
    if restore_recovery_pending(dirs) {
        bail!(
            "Restore recovery required; keep the server stopped and inspect {} before continuing (see Restore recovery in USAGE.md)",
            dirs.root.join(RESTORE_RECOVERY_FILE).display()
        );
    }
    Ok(())
}

/// A known running server refused stopped-state preparation.
#[derive(Debug)]
pub(crate) struct ServerRunning;

impl std::fmt::Display for ServerRunning {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "server is running; stop it or queue the update before applying"
        )
    }
}

impl std::error::Error for ServerRunning {}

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
        let guard = Self::lock(dirs)?;
        require_no_restore_recovery(dirs)?;
        Ok(guard)
    }

    fn lock(dirs: &QumaDirs) -> Result<Arc<Self>> {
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
        guard.validate_ownership(dirs)?;
        Ok(guard)
    }

    pub fn validate(&self, dirs: &QumaDirs) -> Result<()> {
        self.validate_ownership(dirs)?;
        require_no_restore_recovery(dirs)
    }

    fn validate_ownership(&self, dirs: &QumaDirs) -> Result<()> {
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

#[derive(Clone)]
pub struct PreparedUpdate {
    guard: Arc<TransitionGuard>,
    svm: Option<Svm>,
    managed_stop: bool,
}

impl PreparedUpdate {
    pub fn validate(&self, dirs: &QumaDirs) -> Result<()> {
        self.guard.validate(dirs)
    }

    pub(crate) fn guard(&self) -> Arc<TransitionGuard> {
        self.guard.clone()
    }

    pub(crate) fn managed_stop_verified(&self) -> bool {
        self.managed_stop
    }

    pub(crate) fn svm(&self) -> Option<&Svm> {
        self.svm.as_ref()
    }

    pub(crate) fn transition_guard(&self) -> &TransitionGuard {
        &self.guard
    }

    pub(crate) fn retained_transition(&self) -> Arc<TransitionGuard> {
        Arc::clone(&self.guard)
    }
}

/// Recover linked pending updates under already-prepared stopped-server authority,
/// then refuse any source publication that is still dirty.
pub(crate) fn recover_and_require_clean(
    prepared: &PreparedUpdate,
    db: &crate::db::Database,
    dirs: &QumaDirs,
) -> Result<()> {
    prepared.validate(dirs)?;
    crate::ops::recover_pending_updates(prepared, db, dirs)
        .context("pending update recovery failed; preserve its evidence")?;
    require_clean_publication(prepared, db, dirs)
}

pub(crate) fn recover_and_require_clean_shared(
    prepared: &PreparedUpdate,
    db: &Arc<parking_lot::Mutex<crate::db::Database>>,
    dirs: &QumaDirs,
) -> Result<()> {
    prepared.validate(dirs)?;
    crate::ops::recover_pending_updates_shared(prepared, Arc::clone(db), dirs)
        .context("pending update recovery failed; preserve its evidence")?;
    let db = db.lock();
    require_clean_publication(prepared, &db, dirs)
}

pub(crate) fn require_clean_publication(
    prepared: &PreparedUpdate,
    db: &crate::db::Database,
    dirs: &QumaDirs,
) -> Result<()> {
    prepared.validate(dirs)?;
    if let Some(reason) = db.certification_dirty_reason()? {
        bail!("server operation refused: {reason}; resolve the pending publication/update first");
    }
    Ok(())
}

pub(crate) fn preflight_clean_publication(db: &crate::db::Database) -> Result<()> {
    if let Some(reason) = db.certification_dirty_reason()? {
        bail!("server operation refused before lifecycle changes: {reason}");
    }
    Ok(())
}

/// Acquire outside synchronous SVM/DB guards, without blocking the async executor.
pub async fn acquire(dirs: &QumaDirs) -> Result<Arc<TransitionGuard>> {
    let dirs = dirs.clone();
    tokio::task::spawn_blocking(move || TransitionGuard::try_acquire(&dirs)).await?
}

/// Explicit Stop can retain exclusion during a recovery hold. The resulting
/// guard still cannot validate for preparation, Apply, or other mutations.
pub(crate) async fn acquire_for_stop(dirs: &QumaDirs) -> Result<Arc<TransitionGuard>> {
    let dirs = dirs.clone();
    tokio::task::spawn_blocking(move || TransitionGuard::lock(&dirs)).await?
}

/// Inspect under installation ownership without lifecycle changes.
pub async fn check_running(
    guard: &TransitionGuard,
    config: &Config,
    dirs: &QumaDirs,
    container_mgr: Option<&ContainerManager>,
) -> Result<bool> {
    guard.validate(dirs)?;
    server_running_for_update(config, dirs, container_mgr).await
}

/// Local retirement must never stop or detach the operator's server.
pub(crate) async fn require_stopped_unmounted(
    guard: Arc<TransitionGuard>,
    config: &Config,
    dirs: &QumaDirs,
    manager: &ContainerManager,
) -> Result<PreparedUpdate> {
    guard.validate(dirs)?;
    anyhow::ensure!(
        !dirs.is_legacy(),
        "retirement requires a nested server layout"
    );
    let name = config
        .server_container
        .as_deref()
        .context("retirement requires a managed server")?;
    let info = manager.inspect(name).await?;
    let state = info.state.context("managed server state is unknown")?;
    anyhow::ensure!(
        info.id
            .is_some_and(|id| id.len() == 64 && id.bytes().all(|b| b.is_ascii_hexdigit()))
            && info
                .config
                .and_then(|c| c.labels)
                .is_some_and(|labels| labels
                    .get("managed-by")
                    .is_some_and(|owner| owner == "quma"))
            && state.running == Some(false)
            && matches!(
                state.status.as_ref().map(|s| s.as_ref()),
                Some("exited" | "created")
            ),
        "retirement requires a positively stopped Quartermaster server"
    );
    prepare_stopped(
        guard,
        dirs,
        false,
        false,
        None,
        |d| d.spt_overlay().is_mounted(),
        |_| bail!("retirement cannot unmount the server"),
    )
    .await
}

/// Read-only state observation shared by update admission and config views.
/// Mutation still requires stopped-state preparation under the transition guard.
pub(crate) async fn server_running_for_update(
    config: &Config,
    dirs: &QumaDirs,
    container_mgr: Option<&ContainerManager>,
) -> Result<bool> {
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
    Ok(running)
}

/// Prepare an unmanaged config edit after the caller has proved local TCP refusal.
/// Retain the transition guard and recheck strict mount absence without a fallback
/// HTTP probe or any attempt to unmount the operator's runtime.
pub(crate) async fn prepare_unmanaged_config_update(
    guard: Arc<TransitionGuard>,
    dirs: &QumaDirs,
) -> Result<PreparedUpdate> {
    anyhow::ensure!(
        !dirs.is_legacy(),
        "config editing requires a layered runtime"
    );
    prepare_stopped(
        guard,
        dirs,
        false,
        false,
        None,
        |dirs| {
            dirs.spt_overlay().require_unmounted()?;
            Ok(false)
        },
        |_| bail!("unmanaged config preparation cannot unmount the runtime"),
    )
    .await
}

pub async fn prepare_update(
    guard: Arc<TransitionGuard>,
    config: &Config,
    dirs: &QumaDirs,
    container_mgr: Option<&ContainerManager>,
    svm: Option<Svm>,
) -> Result<PreparedUpdate> {
    let running = check_running(&guard, config, dirs, container_mgr).await?;
    prepare_stopped(
        guard,
        dirs,
        config.server_container.is_some(),
        running,
        svm,
        |dirs| Ok(!dirs.is_legacy() && dirs.spt_overlay().is_mounted()?),
        |dirs| dirs.spt_overlay().unmount(),
    )
    .await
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
        return Err(ServerRunning.into());
    }
    let dirs = dirs.clone();
    let prepared = PreparedUpdate {
        guard,
        svm,
        managed_stop: managed,
    };
    tokio::task::spawn_blocking(move || {
        prepared.validate(&dirs)?;
        let _svm = prepared.svm.as_ref().map(|s| s.write());
        if mounted(&dirs)? {
            if !managed { bail!("unmanaged runtime is mounted; stop the server and explicitly unmount it before updating"); }
            unmount(&dirs).context("failed to unmount stopped server runtime; update not applied")?;
        }
        drop(_svm);
        Ok(prepared)
    }).await?
}

/// Run the durable Fika publication boundary with a shared daemon database.
/// The DB lock is held only for snapshots/sealing inside the release module,
/// never across filesystem work.
pub async fn activate_fika_release_shared(
    dirs: &QumaDirs,
    db: Arc<parking_lot::Mutex<crate::db::Database>>,
    prepared: PreparedUpdate,
) -> Result<()> {
    let dirs = dirs.clone();
    tokio::task::spawn_blocking(move || {
        crate::headless::b1::release::activate_release_shared(&dirs, &db, &prepared).map(|_| ())
    })
    .await??;
    Ok(())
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
        mgr.start(container),
    )
    .await
}

async fn start_prepared_inner(
    prepared: PreparedUpdate,
    dirs: &QumaDirs,
    mount: impl FnOnce(&QumaDirs) -> Result<()> + Send + 'static,
    start: impl std::future::Future<Output = Result<()>>,
) -> Result<()> {
    prepared.validate(dirs)?;
    let ownership = prepared.clone();
    let dirs = dirs.clone();
    tokio::task::spawn_blocking(move || {
        ownership.validate(&dirs)?;
        let _svm = ownership.svm().map(|s| s.write());
        mount(&dirs)
    })
    .await??;
    start.await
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
            prepared.clone(),
            db.clone(),
            dirs.clone(),
            Config::default(),
            staging.path().into(),
            vec![crate::spt::mods::ExtractedFile {
                path: path.into(),
                hash: crate::spt::mods::compute_hash_public(b"new"),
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
