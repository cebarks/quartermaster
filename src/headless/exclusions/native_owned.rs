//! Real acceptance lives entirely in a private PID/mount/user namespace.
//! The ordinary test process is a passive launcher and never invokes Podman.
use super::{capture_file, require_success, run_owned_command, OwnedChild, Service};
use crate::{container::ContainerManager, db::Database, dirs::QumaDirs};
use anyhow::{bail, Context, Result};
use std::{
    fs::File,
    io::Write,
    os::{
        fd::{AsRawFd, FromRawFd},
        unix::{
            fs::{FileTypeExt, MetadataExt},
            net::UnixStream,
            process::CommandExt,
        },
    },
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::Arc,
    time::{Duration, Instant},
};

const POSITIVE_SELECTOR: &str = "headless::exclusions::native_tests::native_never_started_creation_prepares_without_boot_or_relaxed_existing_inspection";
const REFUSAL_SELECTOR: &str = "headless::exclusions::native_tests::native_created_preparation_refusal_rolls_back_original_before_cleanup";

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
enum NativeCase {
    TwoBoots,
    PreparationRefusal,
}

impl NativeCase {
    fn selector(self) -> &'static str {
        match self {
            Self::TwoBoots => POSITIVE_SELECTOR,
            Self::PreparationRefusal => REFUSAL_SELECTOR,
        }
    }
}

#[derive(serde::Serialize, serde::Deserialize)]
struct RefusalProof {
    case: NativeCase,
    original_id: String,
    preparation_error: String,
    original_id_404: bool,
    original_name_404: bool,
    first_boot_config_absent: bool,
    entrypoint_absent: bool,
    bootstrap_absent: bool,
}
const MANIFEST: &str = "[{\"ModPath\":\"SPT_Runtime/user/mods/Native/bundles/native.bundle\",\"FileName\":\"native.bundle\",\"Crc\":2776314621,\"Size\":6}]";
const SECOND_MANIFEST: &str = "[{\"ModPath\":\"SPT_Runtime/user/mods/Native/bundles/native.bundle\",\"FileName\":\"native.bundle\",\"Crc\":2776314621,\"Size\":6},{\"ModPath\":\"SPT_Runtime/user/mods/Native/bundles/second.bundle\",\"FileName\":\"second.bundle\",\"Crc\":4082391168,\"Size\":18}]";
const PRIVATE_CONTAINERS_CONF: &str = "[engine]\nlock_type = \"file\"\ncgroup_manager = \"cgroupfs\"\nconmon_cgroup = \"none\"\n[containers]\ncgroups = \"disabled\"\n";

#[derive(serde::Serialize, serde::Deserialize)]
struct Provenance {
    root: PathBuf,
    root_dev: u64,
    root_ino: u64,
    parent_pid_ns: String,
    parent_mount_ns: String,
    parent_net_ns: String,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct Verdict {
    root: PathBuf,
    case: NativeCase,
    pre_cleanup_refusal: Option<RefusalProof>,
    pid_one: bool,
    private_pid: bool,
    private_mount: bool,
    private_net: bool,
    descendants_reaped: bool,
    container_absent: bool,
    mount_absent: bool,
    service_reaped: bool,
    retained_after_quiescence: bool,
    errors: Vec<String>,
}

fn namespace(kind: &str) -> Result<String> {
    Ok(std::fs::read_link(format!("/proc/self/ns/{kind}"))?
        .to_string_lossy()
        .into_owned())
}

fn read_provenance(root: &Path) -> Result<Provenance> {
    let meta = std::fs::symlink_metadata(root)?;
    anyhow::ensure!(meta.is_dir(), "fixture root replaced");
    let file = root.join("namespace-provenance.json");
    let fm = std::fs::symlink_metadata(&file)?;
    anyhow::ensure!(
        fm.is_file() && fm.uid() == unsafe { libc::geteuid() },
        "provenance replaced"
    );
    let proof: Provenance = serde_json::from_reader(File::open(file)?)?;
    anyhow::ensure!(
        proof.root == root && (proof.root_dev, proof.root_ino) == (meta.dev(), meta.ino()),
        "root identity changed"
    );
    Ok(proof)
}

const NSFS_MAGIC: libc::c_long = 0x6e736673;
const NS_GET_USERNS: libc::c_ulong = 0xb701;
const NS_GET_NSTYPE: libc::c_ulong = 0xb703;

struct ParentNamespaces {
    pid: File,
    mnt: File,
    user: File,
    net: File,
}

fn namespace_kind(file: &File, expected: libc::c_int) -> Result<()> {
    let mut stat: libc::statfs = unsafe { std::mem::zeroed() };
    anyhow::ensure!(
        unsafe { libc::fstatfs(file.as_raw_fd(), &mut stat) } == 0,
        "namespace fstatfs: {}",
        std::io::Error::last_os_error()
    );
    anyhow::ensure!(
        stat.f_type == NSFS_MAGIC,
        "inherited descriptor is not NSFS"
    );
    let kind = unsafe { libc::ioctl(file.as_raw_fd(), NS_GET_NSTYPE) };
    anyhow::ensure!(
        kind == expected,
        "inherited descriptor has wrong namespace type: {kind}"
    );
    Ok(())
}

fn same_inode(a: &File, b: &File) -> Result<bool> {
    let x = a.metadata()?;
    let y = b.metadata()?;
    Ok((x.dev(), x.ino()) == (y.dev(), y.ino()))
}

fn parent_handles() -> Result<ParentNamespaces> {
    let raw = std::env::var("QUMA_NATIVE_PARENT_NS_FDS")
        .context("missing inherited parent namespace handles")?;
    let numbers: Vec<i32> = raw
        .split(',')
        .map(str::parse)
        .collect::<std::result::Result<_, _>>()?;
    anyhow::ensure!(
        numbers.len() == 4
            && numbers.iter().all(|n| *n >= 3)
            && numbers
                .iter()
                .enumerate()
                .all(|(i, n)| numbers[..i].iter().all(|other| other != n)),
        "invalid parent namespace descriptor list"
    );
    let mut copies = Vec::new();
    for number in numbers {
        let dup = unsafe { libc::fcntl(number, libc::F_DUPFD_CLOEXEC, 3) };
        anyhow::ensure!(
            dup >= 0,
            "parent namespace descriptor missing: {}",
            std::io::Error::last_os_error()
        );
        let flags = unsafe { libc::fcntl(number, libc::F_GETFD) };
        anyhow::ensure!(
            flags >= 0
                && unsafe { libc::fcntl(number, libc::F_SETFD, flags | libc::FD_CLOEXEC) } == 0,
            "cannot restore CLOEXEC on parent namespace descriptor"
        );
        copies.push(unsafe { File::from_raw_fd(dup) });
    }
    let mut it = copies.into_iter();
    let parent = ParentNamespaces {
        pid: it.next().unwrap(),
        mnt: it.next().unwrap(),
        user: it.next().unwrap(),
        net: it.next().unwrap(),
    };
    namespace_kind(&parent.pid, libc::CLONE_NEWPID)?;
    namespace_kind(&parent.mnt, libc::CLONE_NEWNS)?;
    namespace_kind(&parent.user, libc::CLONE_NEWUSER)?;
    namespace_kind(&parent.net, libc::CLONE_NEWNET)?;
    Ok(parent)
}

fn owned_by_current_userns(ns: &File, current: &File) -> Result<bool> {
    let fd = unsafe { libc::ioctl(ns.as_raw_fd(), NS_GET_USERNS) };
    anyhow::ensure!(
        fd >= 0,
        "NS_GET_USERNS failed: {}",
        std::io::Error::last_os_error()
    );
    let owner = unsafe { File::from_raw_fd(fd) };
    namespace_kind(&owner, libc::CLONE_NEWUSER)?;
    same_inode(&owner, current)
}

fn private_birth_propagation() -> Result<()> {
    let mounts = std::fs::read_to_string("/proc/self/mountinfo")?;
    anyhow::ensure!(!mounts.is_empty(), "empty namespace mountinfo");
    for line in mounts.lines() {
        let (prefix, _) = line.split_once(" - ").context("malformed mountinfo")?;
        anyhow::ensure!(
            !prefix
                .split_whitespace()
                .skip(6)
                .any(|tag| tag.starts_with("shared:")
                    || tag.starts_with("master:")
                    || tag.starts_with("propagate_from:")),
            "shared/slave mount propagation at namespace birth"
        );
    }
    Ok(())
}

fn confined(root: &Path, parent: &ParentNamespaces, birth: bool) -> Result<Provenance> {
    let proof = read_provenance(root)?; // diagnostic identity; never namespace authority
    let pid = File::open("/proc/self/ns/pid")?;
    let mnt = File::open("/proc/self/ns/mnt")?;
    let user = File::open("/proc/self/ns/user")?;
    let net = File::open("/proc/self/ns/net")?;
    namespace_kind(&pid, libc::CLONE_NEWPID)?;
    namespace_kind(&mnt, libc::CLONE_NEWNS)?;
    namespace_kind(&user, libc::CLONE_NEWUSER)?;
    namespace_kind(&net, libc::CLONE_NEWNET)?;
    anyhow::ensure!(unsafe { libc::getpid() } == 1, "not namespace PID1");
    anyhow::ensure!(
        !same_inode(&pid, &parent.pid)?
            && !same_inode(&mnt, &parent.mnt)?
            && !same_inode(&user, &parent.user)?
            && !same_inode(&net, &parent.net)?,
        "inherited parent namespace reused"
    );
    anyhow::ensure!(
        owned_by_current_userns(&pid, &user)?
            && owned_by_current_userns(&mnt, &user)?
            && owned_by_current_userns(&net, &user)?,
        "PID/mount namespace not owned by current user namespace"
    );
    if birth {
        private_birth_propagation()?;
    }
    Ok(proof)
}

pub(super) fn launch() {
    launch_case(NativeCase::TwoBoots);
}

pub(super) fn launch_refusal() {
    launch_case(NativeCase::PreparationRefusal);
}

fn launch_case(case: NativeCase) {
    if let Some(root) = std::env::var_os("QUMA_NATIVE_OWNED_INNER") {
        let root = PathBuf::from(root);
        let result = inner(&root, case);
        if let Err(error) = result {
            panic!("native inner retained={} error={error:#}", root.display());
        }
        return;
    }
    outer(case).unwrap();
}

fn outer(case: NativeCase) -> Result<()> {
    let root = tempfile::tempdir()?.keep(); // retained as inert diagnostic evidence
    let meta = std::fs::metadata(&root)?;
    let proof = Provenance {
        root: root.clone(),
        root_dev: meta.dev(),
        root_ino: meta.ino(),
        parent_pid_ns: namespace("pid")?,
        parent_mount_ns: namespace("mnt")?,
        parent_net_ns: namespace("net")?,
    };
    let mut f = capture_file(&root.join("namespace-provenance.json"))?;
    serde_json::to_writer(&mut f, &proof)?;
    f.sync_all()?;
    let capture = root.join("launcher-capture");
    std::fs::create_dir(&capture)?;
    let parent_ns = [
        File::open("/proc/self/ns/pid")?,
        File::open("/proc/self/ns/mnt")?,
        File::open("/proc/self/ns/user")?,
        File::open("/proc/self/ns/net")?,
    ];
    let inherited = parent_ns.each_ref().map(AsRawFd::as_raw_fd);
    let mut command = Command::new("unshare");
    command
        .args([
            "--user",
            "--map-auto",
            "--map-root-user",
            "--setgroups=allow",
            "--mount",
            "--pid",
            "--fork",
            "--net",
            "--mount-proc",
            "--propagation",
            "private",
            "--kill-child=KILL",
            "--",
        ])
        .arg(std::env::current_exe()?)
        .args(["--exact", case.selector(), "--nocapture"])
        .env("QUMA_NATIVE_OWNED_INNER", &root)
        .env(
            "QUMA_NATIVE_PARENT_NS_FDS",
            format!(
                "{},{},{},{}",
                inherited[0], inherited[1], inherited[2], inherited[3]
            ),
        )
        .env_remove("DOCKER_HOST")
        .env_remove("XDG_RUNTIME_DIR");
    // Only the forked child clears CLOEXEC; the ordinary parent retains its defaults.
    unsafe {
        command.pre_exec(move || {
            for fd in inherited {
                let flags = libc::fcntl(fd, libc::F_GETFD);
                if flags < 0 || libc::fcntl(fd, libc::F_SETFD, flags & !libc::FD_CLOEXEC) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
            }
            Ok(())
        });
    }
    let stdout = capture.join("stdout");
    let stderr = capture.join("stderr");
    command.stdout(Stdio::from(capture_file(&stdout)?));
    command.stderr(Stdio::from(capture_file(&stderr)?));
    let mut launcher = OwnedChild::new(command.spawn().context("spawn namespace launcher")?);
    let started = Instant::now();
    // Never force-return from a timed-out launcher: it owns the namespace-init wait.
    let status = loop {
        match launcher.child.wait() {
            Ok(status) => {
                launcher.reaped = true;
                break status;
            }
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) => {
                let diagnostic = format!(
                    "launcher wait unknown; retaining root={} stdout={} stderr={}: {error}",
                    root.display(),
                    stdout.display(),
                    stderr.display()
                );
                eprintln!("{diagnostic}");
                // Unknown launcher custody is never converted into a positive wait.
                loop {
                    std::thread::park_timeout(Duration::from_secs(1));
                }
            }
        }
    };
    anyhow::ensure!(started.elapsed() <= Duration::from_secs(240),
        "namespace launcher exceeded failure threshold; positively reaped status={status:?} retained={} stdout={} stderr={}",
        root.display(), stdout.display(), stderr.display());
    anyhow::ensure!(status.success(),
        "namespace init/test failed; positively reaped status={status:?} retained={} stdout={} stderr={}",
        root.display(), stdout.display(), stderr.display());
    let report: Verdict = serde_json::from_reader(File::open(root.join("owned-verdict.json"))?)?;
    anyhow::ensure!(report.root == root, "inner report belongs to another root");
    anyhow::ensure!(
        report.case == case,
        "inner report belongs to another native case"
    );
    anyhow::ensure!(
        match case {
            NativeCase::TwoBoots => report.pre_cleanup_refusal.is_none(),
            NativeCase::PreparationRefusal =>
                report.pre_cleanup_refusal.as_ref().is_some_and(|proof| {
                    proof.case == case
                        && !proof.original_id.is_empty()
                        && !proof.preparation_error.is_empty()
                        && proof.original_id_404
                        && proof.original_name_404
                        && proof.first_boot_config_absent
                        && proof.entrypoint_absent
                        && proof.bootstrap_absent
                }),
        },
        "native case evidence missing; retained={}",
        root.display()
    );
    anyhow::ensure!(
        report.pid_one
            && report.private_pid
            && report.private_mount
            && report.private_net
            && report.descendants_reaped
            && report.container_absent
            && report.mount_absent
            && report.service_reaped
            && report.retained_after_quiescence
            && report.errors.is_empty(),
        "unqualified native report; retained={}: {}",
        root.display(),
        serde_json::to_string(&report)?
    );
    println!(
        "native retained-after-quiescence={} report={}",
        root.display(),
        root.join("owned-verdict.json").display()
    );
    Ok(())
}

// Only PID1 in the proven private namespace may signal the namespace's other processes.
// Wait until ECHILD while the original guard is still held; a deadline is a failure
// threshold, not permission to drop guard custody with descendants alive.
fn terminate_and_reap(root: &Path, parent: &ParentNamespaces) -> Result<()> {
    confined(root, parent, false)?;
    let signalled = unsafe { libc::kill(-1, libc::SIGKILL) };
    if signalled != 0 {
        let error = std::io::Error::last_os_error();
        anyhow::ensure!(
            error.raw_os_error() == Some(libc::ESRCH),
            "namespace termination: {error}"
        );
    }
    loop {
        let mut status = 0;
        let pid = unsafe { libc::waitpid(-1, &mut status, 0) };
        if pid > 0 {
            continue;
        }
        let error = std::io::Error::last_os_error();
        if error.raw_os_error() == Some(libc::ECHILD) {
            return Ok(());
        }
        if error.raw_os_error() == Some(libc::EINTR) {
            continue;
        }
        bail!("namespace descendant reap unknown: {error}");
    }
}

fn directory_identity(path: &Path, handle: &File) -> Result<()> {
    let current = std::fs::symlink_metadata(path)?;
    let original = handle.metadata()?;
    anyhow::ensure!(
        current.is_dir() && (current.dev(), current.ino()) == (original.dev(), original.ino()),
        "owned directory identity changed: {}",
        path.display()
    );
    Ok(())
}

struct PinnedSocket {
    file: File,
    identity: (u64, u64, u32),
}

impl PinnedSocket {
    fn pin(path: &Path, original: (u64, u64, u32), expected_pid: u32) -> Result<Self> {
        let raw = std::ffi::CString::new(path.as_os_str().as_encoded_bytes())?;
        let fd = unsafe {
            libc::open(
                raw.as_ptr(),
                libc::O_PATH | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        anyhow::ensure!(
            fd >= 0,
            "pin original socket: {}",
            std::io::Error::last_os_error()
        );
        let file = unsafe { File::from_raw_fd(fd) };
        let meta = file.metadata()?;
        anyhow::ensure!(
            meta.file_type().is_socket()
                && meta.uid() == unsafe { libc::geteuid() }
                && (meta.dev(), meta.ino(), meta.uid()) == original,
            "pinned endpoint differs from original captured socket inode"
        );
        let pin = Self {
            file,
            identity: (meta.dev(), meta.ino(), meta.uid()),
        };
        pin.validate_peer(expected_pid)?;
        Ok(pin)
    }

    fn address(&self) -> String {
        format!("/proc/self/fd/{}", self.file.as_raw_fd())
    }

    fn validate_peer(&self, expected_pid: u32) -> Result<()> {
        let meta = self.file.metadata()?;
        anyhow::ensure!(
            meta.file_type().is_socket() && (meta.dev(), meta.ino(), meta.uid()) == self.identity,
            "pinned socket FD inode changed"
        );
        let connection =
            UnixStream::connect(self.address()).context("original pinned listener unavailable")?;
        let mut cred: libc::ucred = unsafe { std::mem::zeroed() };
        let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
        anyhow::ensure!(
            unsafe {
                libc::getsockopt(
                    connection.as_raw_fd(),
                    libc::SOL_SOCKET,
                    libc::SO_PEERCRED,
                    (&mut cred as *mut libc::ucred).cast(),
                    &mut len,
                )
            } == 0
                && len as usize == std::mem::size_of::<libc::ucred>(),
            "SO_PEERCRED unavailable"
        );
        anyhow::ensure!(
            cred.pid == expected_pid as libc::pid_t && cred.uid == unsafe { libc::geteuid() },
            "original private service peer mismatch pid={} uid={} expected_pid={expected_pid}",
            cred.pid,
            cred.uid
        );
        Ok(())
    }

    fn docker(&self, service: &mut Service) -> Result<bollard::Docker> {
        let pid = service.0.child.id();
        anyhow::ensure!(
            service.0.child.try_wait()?.is_none(),
            "original service already exited"
        );
        self.validate_peer(pid)?;
        Ok(bollard::Docker::connect_with_unix(
            &format!("unix://{}", self.address()),
            2,
            bollard::API_DEFAULT_VERSION,
        )?)
    }
}

#[derive(Clone, PartialEq, Eq)]
struct MountEntry {
    id: u64,
    parent: u64,
    root: String,
    point: PathBuf,
    kind: String,
}

fn mount_entries() -> Result<Vec<MountEntry>> {
    std::fs::read_to_string("/proc/self/mountinfo")?
        .lines()
        .map(|line| {
            let (left, right) = line.split_once(" - ").context("malformed mountinfo")?;
            let fields: Vec<_> = left.split_whitespace().collect();
            let kinds: Vec<_> = right.split_whitespace().collect();
            anyhow::ensure!(
                fields.len() >= 6 && kinds.len() >= 2,
                "incomplete mountinfo"
            );
            Ok(MountEntry {
                id: fields[0].parse()?,
                parent: fields[1].parse()?,
                root: fields[3].to_owned(),
                point: PathBuf::from(fields[4]),
                kind: kinds[0].to_owned(),
            })
        })
        .collect()
}

struct BindProof {
    root: String,
    kind: String,
}

fn bind_proof(source: &Path) -> Result<BindProof> {
    let mounts = mount_entries()?;
    let base = mounts
        .iter()
        .filter(|m| source.starts_with(&m.point))
        .max_by_key(|m| m.point.as_os_str().len())
        .context("source mount missing")?;
    let relative = source.strip_prefix(&base.point)?;
    Ok(BindProof {
        root: Path::new(&base.root).join(relative).display().to_string(),
        kind: base.kind.clone(),
    })
}

fn exact_bind(mounts: &[MountEntry], target: &Path, proof: &BindProof) -> Result<bool> {
    let entries: Vec<_> = mounts.iter().filter(|m| m.point == target).collect();
    anyhow::ensure!(
        entries.len() <= 1,
        "stacked or foreign mounts at {}",
        target.display()
    );
    let Some(entry) = entries.first() else {
        return Ok(false);
    };
    anyhow::ensure!(
        entry.root == proof.root && entry.kind == proof.kind,
        "mount at {} is not the captured private bind",
        target.display()
    );
    Ok(true)
}

fn syscall_mount(source: &Path, target: &Path) -> Result<()> {
    use std::os::unix::ffi::OsStrExt;
    let src = std::ffi::CString::new(source.as_os_str().as_bytes())?;
    let dst = std::ffi::CString::new(target.as_os_str().as_bytes())?;
    anyhow::ensure!(
        unsafe {
            libc::mount(
                src.as_ptr(),
                dst.as_ptr(),
                std::ptr::null(),
                libc::MS_BIND,
                std::ptr::null(),
            )
        } == 0,
        "private bind mount {} -> {}: {}",
        source.display(),
        target.display(),
        std::io::Error::last_os_error()
    );
    Ok(())
}

fn syscall_unmount(target: &Path) -> Result<()> {
    use std::os::unix::ffi::OsStrExt;
    let dst = std::ffi::CString::new(target.as_os_str().as_bytes())?;
    anyhow::ensure!(
        unsafe { libc::umount2(dst.as_ptr(), 0) } == 0,
        "normal unmount {}: {}",
        target.display(),
        std::io::Error::last_os_error()
    );
    Ok(())
}

// Mount IDs distinguish the original (possibly covered) /run tree from the
// single newly owned alias. We never unmount a covered preexisting mount.
struct OwnedRunAlias {
    source: PathBuf,
    source_handle: File,
    lock_handle: File,
    original_target: File,
    proof: BindProof,
    original_mounts: Vec<MountEntry>,
    alias_id: Option<u64>,
    mounted: bool,
}

impl OwnedRunAlias {
    fn new(root: &Path) -> Result<Self> {
        let source = root.join("runtime-run");
        std::fs::create_dir(&source)?;
        std::fs::create_dir(source.join("lock"))?;
        let target = Path::new("/run");
        anyhow::ensure!(
            std::fs::symlink_metadata(target)?.file_type().is_dir(),
            "original /run is not a directory"
        );
        Ok(Self {
            proof: bind_proof(&source)?,
            source_handle: File::open(&source)?,
            lock_handle: File::open(source.join("lock"))?,
            source,
            original_target: File::open(target)?,
            original_mounts: mount_entries()?
                .into_iter()
                .filter(|m| m.point.starts_with(target))
                .collect(),
            alias_id: None,
            mounted: false,
        })
    }

    fn new_mounts<'a>(&self, mounts: &'a [MountEntry]) -> Vec<&'a MountEntry> {
        mounts
            .iter()
            .filter(|m| {
                m.point.starts_with("/run")
                    && !self.original_mounts.iter().any(|old| old.id == m.id)
            })
            .collect()
    }

    fn verify(&self) -> Result<()> {
        directory_identity(&self.source, &self.source_handle)?;
        directory_identity(&self.source.join("lock"), &self.lock_handle)?;
        let mounts = mount_entries()?;
        for original in &self.original_mounts {
            match mounts.iter().find(|entry| entry.id == original.id) {
                Some(entry) => {
                    anyhow::ensure!(entry == original, "preexisting covered /run mount changed")
                }
                None => anyhow::ensure!(
                    self.mounted,
                    "preexisting /run mount missing after alias removal"
                ),
            }
        }
        let new = self.new_mounts(&mounts);
        if self.mounted {
            let [alias] = new.as_slice() else {
                bail!("new foreign/stacked mount under private /run");
            };
            anyhow::ensure!(
                Some(alias.id) == self.alias_id
                    && alias.point == Path::new("/run")
                    && alias.root == self.proof.root
                    && alias.kind == self.proof.kind,
                "private /run alias identity changed"
            );
            directory_identity(Path::new("/run"), &self.source_handle)?;
            directory_identity(Path::new("/run/lock"), &self.lock_handle)?;
        } else {
            anyhow::ensure!(new.is_empty(), "foreign mount under original /run");
            directory_identity(Path::new("/run"), &self.original_target)?;
        }
        Ok(())
    }

    fn bind(&mut self, root: &Path, parent: &ParentNamespaces) -> Result<()> {
        confined(root, parent, false)?;
        self.verify()?;
        syscall_mount(&self.source, Path::new("/run"))?;
        self.mounted = true;
        let mounts = mount_entries()?;
        let new = self.new_mounts(&mounts);
        let [alias] = new.as_slice() else {
            bail!("cannot identify unique new private /run mount ID");
        };
        self.alias_id = Some(alias.id);
        self.verify()
    }

    fn unmount_after_quiescence(&mut self) -> Result<()> {
        self.verify()?;
        if self.mounted {
            syscall_unmount(Path::new("/run"))?;
            self.mounted = false;
        }
        self.verify()
    }
}

fn cleanup_storage_bind(
    root: &Path,
    storage: &File,
    overlay: &File,
    proof: &BindProof,
) -> Result<()> {
    let target = root.join("storage/overlay");
    directory_identity(&root.join("storage"), storage)?;
    directory_identity(&target, overlay)?;
    let mounts = mount_entries()?;
    let under: Vec<_> = mounts
        .iter()
        .filter(|m| m.point.starts_with(root))
        .collect();
    anyhow::ensure!(
        under.iter().all(|m| m.point == target) && under.len() <= 1,
        "foreign/extra mount under fixture root"
    );
    if exact_bind(&mounts, &target, proof)? {
        syscall_unmount(&target)?;
    }
    anyhow::ensure!(
        !mount_entries()?.iter().any(|m| m.point.starts_with(root)),
        "fixture mount remains after exact unmount"
    );
    directory_identity(&target, overlay)?;
    Ok(())
}

// Harmless proof-only control: OCI devpts uses ttygid 5. Never call in the
// native body; this runs only after the existing kernel namespace boundary.
#[cfg(test)]
fn prove_private_devpts_gid5(root: &Path, parent: &ParentNamespaces) -> Result<()> {
    confined(root, parent, true)?;
    let groups = [0 as libc::gid_t, 5 as libc::gid_t];
    anyhow::ensure!(
        unsafe { libc::setgroups(groups.len(), groups.as_ptr()) } == 0,
        "private mapped supplementary groups 0/5 unavailable: {}",
        std::io::Error::last_os_error()
    );
    let target = root.join("devpts-gid5-probe");
    std::fs::create_dir(&target)?;
    use std::os::unix::ffi::OsStrExt;
    let path = std::ffi::CString::new(target.as_os_str().as_bytes())?;
    let devpts = c"devpts";
    let options = c"newinstance,gid=5,mode=0620,ptmxmode=0666";
    anyhow::ensure!(
        unsafe {
            libc::mount(
                devpts.as_ptr(),
                path.as_ptr(),
                devpts.as_ptr(),
                libc::MS_NOSUID | libc::MS_NOEXEC,
                options.as_ptr().cast(),
            )
        } == 0,
        "private devpts gid5 mount unavailable: {}",
        std::io::Error::last_os_error()
    );
    anyhow::ensure!(
        mount_entries()?
            .iter()
            .any(|entry| entry.point == target && entry.kind == "devpts"),
        "private devpts mount not observed"
    );
    syscall_unmount(&target)?;
    anyhow::ensure!(
        !mount_entries()?.iter().any(|entry| entry.point == target),
        "private devpts mount remained"
    );
    Ok(())
}

fn bring_up_private_loopback(root: &Path, parent: &ParentNamespaces) -> Result<()> {
    confined(root, parent, false)?;
    let dir = root.join("capture-loopback");
    std::fs::create_dir(&dir)?;
    let mut cmd = Command::new("ip");
    cmd.args(["link", "set", "dev", "lo", "up"]);
    require_success(
        &run_owned_command(cmd, Instant::now() + Duration::from_secs(5), &dir)?,
        "private loopback",
    )
}

fn mount_absent(root: &Path) -> Result<bool> {
    let mounts = std::fs::read_to_string("/proc/self/mountinfo")?;
    Ok(!mounts.lines().any(|line| {
        line.split_whitespace().nth(4).is_some_and(|point| {
            point == root.to_string_lossy() || point.starts_with(&format!("{}/", root.display()))
        })
    }))
}

fn retain_custody(
    root: &Path,
    reason: &str,
    _guard: &super::super::PreparationGuard,
    _root_handle: &File,
    _storage_handle: &Option<File>,
) -> ! {
    // This one-time diagnostic goes to the already captured launcher stderr;
    // never publish through a root path whose identity may have changed.
    eprintln!(
        "native custody unresolved: {reason}; retained root={}; guard and directory handles held",
        root.display()
    );
    loop {
        std::thread::park_timeout(Duration::from_secs(1));
    }
}

fn inner(root: &Path, case: NativeCase) -> Result<()> {
    let parent = parent_handles()?;
    confined(root, &parent, true)?;
    let root_handle = File::open(root)?;
    std::fs::create_dir_all(root.join("storage/overlay"))?;
    std::fs::create_dir(root.join("networks"))?;
    let storage_handle = Some(File::open(root.join("storage"))?);
    let overlay_handle = File::open(root.join("storage/overlay"))?;
    let storage_bind = bind_proof(&root.join("storage/overlay"))?;
    let mut run_alias = OwnedRunAlias::new(root)?;
    let mut verdict = Verdict {
        root: root.to_owned(),
        case,
        pre_cleanup_refusal: None,
        pid_one: true,
        private_pid: true,
        private_mount: true,
        private_net: true,
        descendants_reaped: false,
        container_absent: false,
        mount_absent: false,
        service_reaped: false,
        retained_after_quiescence: false,
        errors: Vec::new(),
    };
    let dirs = QumaDirs::from_root(root.join("installation"));
    for dir in [
        dirs.headless_base.clone(),
        dirs.headless_overlay(1),
        dirs.mod_overlay(),
    ] {
        std::fs::create_dir_all(dir)?;
    }
    let transition = crate::server_transition::TransitionGuard::try_acquire(&dirs)?;
    let policy = Arc::new(super::super::PolicyOperationGuard::acquire(&dirs, 1)?);
    let guard = super::super::PreparationGuard::from_held(&dirs, 1, transition, policy)?;
    let receipt = Arc::new(parking_lot::Mutex::new(None));
    let initial = Arc::new(parking_lot::Mutex::new(None));
    let mut service: Option<Service> = None;
    let mut endpoint: Option<PinnedSocket> = None;
    // All setup, threads, consumer and cleanup are owned by this PID1 context.
    let operation = std::panic::catch_unwind(std::panic::AssertUnwindSafe(
        || -> Result<Option<RefusalProof>> {
            bring_up_private_loopback(root, &parent)?;
            run_alias.bind(root, &parent)?;
            let socket = root.join("podman.sock");
            let (image, original_socket) = setup_image_and_service(root, &mut service, &socket)?;
            let live = service.as_mut().context("original service missing")?;
            anyhow::ensure!(
                live.0.child.try_wait()?.is_none(),
                "original service already exited"
            );
            endpoint = Some(PinnedSocket::pin(
                &socket,
                original_socket,
                live.0.child.id(),
            )?);
            let docker = endpoint
                .as_ref()
                .context("original pin missing")?
                .docker(live)?;
            let manager =
                ContainerManager::with_test_connection(docker, receipt.clone(), initial.clone());
            let runtime = tokio::runtime::Runtime::new()?;
            let result = runtime.block_on(consumer(
                root, &dirs, &manager, &image, &guard, &receipt, case,
            ));
            drop(runtime); // join spawn-capable Tokio threads before descendant reap
            result
        },
    ));
    match operation {
        Ok(Ok(proof)) => verdict.pre_cleanup_refusal = proof,
        Ok(Err(error)) => verdict.errors.push(format!("operation: {error:#}")),
        Err(panic) => verdict.errors.push(format!(
            "operation panic: {}",
            super::panic_message(&*panic)
        )),
    }
    if let Some(inspect) = initial.lock().clone() {
        match serde_json::to_vec_pretty(&inspect) {
            Ok(bytes) => {
                if let Err(error) = std::fs::write(root.join("initial-created-inspect.json"), bytes)
                {
                    verdict
                        .errors
                        .push(format!("initial inspect evidence: {error:#}"));
                }
            }
            Err(error) => verdict
                .errors
                .push(format!("initial inspect serialization: {error:#}")),
        }
    } else if receipt.lock().is_some() {
        verdict
            .errors
            .push("create response exists without initial inspect evidence".into());
    }
    // Every Bollard reconnect uses the held original inode and the live original peer.
    if let Some(pin) = &endpoint {
        let reconnect = service
            .as_mut()
            .context("original service missing")
            .and_then(|live| pin.docker(live));
        match reconnect {
            Ok(docker) => {
                let manager = ContainerManager::with_test_connection(
                    docker,
                    receipt.clone(),
                    initial.clone(),
                );
                match tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    Ok(rt) => {
                        let result = (|| -> Result<()> {
                            directory_identity(root, &root_handle)?;
                            directory_identity(
                                &root.join("storage"),
                                storage_handle.as_ref().context("storage handle missing")?,
                            )?;
                            rt.block_on(remove_exact(
                                root, &dirs, &guard, &manager, &receipt, &parent,
                            ))
                        })();
                        drop(rt);
                        match result {
                            Ok(()) => verdict.container_absent = true,
                            Err(error) => {
                                verdict.errors.push(format!("container cleanup: {error:#}"))
                            }
                        }
                    }
                    Err(error) => verdict.errors.push(format!("cleanup runtime: {error:#}")),
                }
            }
            Err(error) => verdict
                .errors
                .push(format!("pinned peer reconnect: {error:#}")),
        }
    } else {
        verdict
            .errors
            .push("private endpoint unavailable; container absence unproven".into());
    }
    let overlay = dirs.headless_overlay_mount(1);
    if let Err(error) = overlay.unmount() {
        verdict
            .errors
            .push(format!("known FUSE unmount: {error:#}"));
    }
    if let Some(mut owned) = service {
        // Never abandon direct service custody on a five-second failure threshold.
        loop {
            match owned.shutdown() {
                Ok(_) => {
                    verdict.service_reaped = true;
                    break;
                }
                Err(error) => {
                    verdict
                        .errors
                        .push(format!("service reap exceeded reserve: {error:#}"));
                    std::thread::sleep(Duration::from_millis(50));
                }
            }
        }
    } else {
        verdict.service_reaped = true;
    }
    match terminate_and_reap(root, &parent) {
        Ok(()) => verdict.descendants_reaped = true,
        Err(error) => {
            retain_custody(
                root,
                &format!("namespace reap: {error:#}"),
                &guard,
                &root_handle,
                &storage_handle,
            );
        }
    }
    if let Err(error) = directory_identity(root, &root_handle)
        .and_then(|_| {
            cleanup_storage_bind(
                root,
                storage_handle.as_ref().context("storage handle missing")?,
                &overlay_handle,
                &storage_bind,
            )
        })
        .and_then(|_| run_alias.unmount_after_quiescence())
    {
        retain_custody(
            root,
            &format!("exact private bind cleanup: {error:#}"),
            &guard,
            &root_handle,
            &storage_handle,
        );
    }
    verdict.mount_absent = match mount_absent(root) {
        Ok(absent) => absent,
        Err(error) => {
            retain_custody(
                root,
                &format!("mount observation unknown: {error:#}"),
                &guard,
                &root_handle,
                &storage_handle,
            );
        }
    };
    if !verdict.mount_absent {
        retain_custody(
            root,
            "mount remains attached under retained root",
            &guard,
            &root_handle,
            &storage_handle,
        );
    }
    if let Err(error) = directory_identity(root, &root_handle)
        .and_then(|_| {
            directory_identity(
                &root.join("storage"),
                storage_handle.as_ref().context("storage handle missing")?,
            )
        })
        .and_then(|_| directory_identity(&root.join("storage/overlay"), &overlay_handle))
        .and_then(|_| run_alias.verify())
        .and_then(|_| confined(root, &parent, false).map(|_| ()))
        .and_then(|_| guard.validate(&dirs, 1))
    {
        retain_custody(
            root,
            &format!("final identity/guard proof: {error:#}"),
            &guard,
            &root_handle,
            &storage_handle,
        );
    }
    verdict.retained_after_quiescence = verdict.descendants_reaped && verdict.mount_absent;
    drop(guard);
    let mut file = capture_file(&root.join("owned-verdict.json"))?;
    serde_json::to_writer(&mut file, &verdict)?;
    file.sync_all()?; // immutable sealed report; no later edits
    anyhow::ensure!(
        verdict.errors.is_empty()
            && verdict.container_absent
            && verdict.service_reaped
            && verdict.retained_after_quiescence,
        "owned fixture failed; retained={} report=owned-verdict.json",
        root.display()
    );
    Ok(())
}

fn registry_preserves_seed(bytes: &[u8]) -> bool {
    bytes.starts_with(b"native-wine-registry")
}

fn typed_not_found(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<bollard::errors::Error>()
        .is_some_and(|e| {
            matches!(
                e,
                bollard::errors::Error::DockerResponseServerError {
                    status_code: 404,
                    ..
                }
            )
        })
}

fn initial_404_name_absent(id_error: &anyhow::Error, named: Result<Option<String>>) -> Result<()> {
    anyhow::ensure!(typed_not_found(id_error), "initial ID absence unproven");
    match named {
        Err(error) if typed_not_found(&error) => Ok(()),
        Err(error) => Err(error).context("created name absence unproven"),
        Ok(id) => bail!("created name present or identity unknown: {id:?}"),
    }
}

#[test]
fn wine_registry_preservation_control() {
    assert!(registry_preserves_seed(b"native-wine-registry"));
    assert!(registry_preserves_seed(
        b"native-wine-registry\n[Software\\Wine\\DllOverrides]\n\"winhttp\"=\"native,builtin\"\n"
    ));
    assert!(!registry_preserves_seed(
        b"changed-wine-registry\n[Software\\Wine\\DllOverrides]\n"
    ));
}

#[test]
fn initial_exact_id_404_requires_name_404() {
    let error = |status| -> anyhow::Error {
        bollard::errors::Error::DockerResponseServerError {
            status_code: status,
            message: "missing".into(),
        }
        .into()
    };
    assert!(initial_404_name_absent(&error(404), Err(error(404))).is_ok());
    assert!(initial_404_name_absent(&error(500), Err(error(404))).is_err());
    assert!(initial_404_name_absent(&anyhow::anyhow!("network error"), Err(error(404))).is_err());
    assert!(initial_404_name_absent(&error(404), Err(error(500))).is_err());
    assert!(initial_404_name_absent(&error(404), Err(anyhow::anyhow!("network error"))).is_err());
    assert!(initial_404_name_absent(&error(404), Ok(Some("replacement".into()))).is_err());
    assert!(initial_404_name_absent(&error(404), Ok(None)).is_err());
}

async fn remove_exact(
    root: &Path,
    dirs: &QumaDirs,
    guard: &super::super::PreparationGuard,
    manager: &ContainerManager,
    receipt: &Arc<parking_lot::Mutex<Option<String>>>,
    parent: &ParentNamespaces,
) -> Result<()> {
    let id = receipt
        .lock()
        .clone()
        .context("no successful create response; absence unproven")?;
    confined(root, parent, false)?;
    guard.validate(dirs, 1)?;
    let info = match manager.inspect(&id).await {
        Ok(info) => info,
        Err(error) if typed_not_found(&error) => {
            guard.validate(dirs, 1)?;
            let named = manager.inspect("fika-headless-1").await.map(|info| info.id);
            initial_404_name_absent(&error, named)?;
            guard.validate(dirs, 1)?;
            return Ok(());
        }
        Err(error) => return Err(error).context("exact create response no longer inspectable"),
    };
    anyhow::ensure!(
        info.id.as_deref() == Some(id.as_str()),
        "created ID replaced"
    );
    let named = manager.inspect("fika-headless-1").await?;
    anyhow::ensure!(
        named.id.as_deref() == Some(id.as_str()),
        "created name replaced"
    );
    let status = info
        .state
        .as_ref()
        .and_then(|s| s.status.as_ref())
        .map(AsRef::as_ref);
    if matches!(status, Some("running") | Some("restarting")) {
        manager.stop(&id).await?;
    }
    let stopped = manager.inspect(&id).await?;
    let terminal = stopped
        .state
        .as_ref()
        .and_then(|s| s.status.as_ref())
        .map(AsRef::as_ref);
    anyhow::ensure!(
        matches!(terminal, Some("exited") | Some("created")),
        "original container not stopped: {terminal:?}"
    );
    guard.validate(dirs, 1)?;
    manager.remove_container(&id).await?;
    match manager.inspect(&id).await {
        Err(error)
            if error
                .downcast_ref::<bollard::errors::Error>()
                .is_some_and(|e| {
                    matches!(
                        e,
                        bollard::errors::Error::DockerResponseServerError {
                            status_code: 404,
                            ..
                        }
                    )
                }) =>
        {
            Ok(())
        }
        Err(error) => Err(error).context("container absence not positively established"),
        Ok(_) => bail!("original created container still present"),
    }
}

fn private_podman_command(args: &[&str], config: &Path) -> Command {
    let mut cmd = Command::new("podman");
    cmd.args(args)
        .env("CONTAINERS_CONF", config)
        .env_remove("CONTAINERS_CONF_OVERRIDE")
        .env_remove("CONTAINERS_STORAGE_CONF")
        .env_remove("CONTAINER_HOST")
        .env_remove("CONTAINER_CONNECTION")
        .env_remove("CONTAINER_SSHKEY")
        .env_remove("PODMAN_HOST")
        .env_remove("DOCKER_HOST")
        .env_remove("DBUS_SESSION_BUS_ADDRESS")
        .env_remove("DBUS_SYSTEM_BUS_ADDRESS")
        .env_remove("DBUS_STARTER_ADDRESS")
        .env_remove("DBUS_STARTER_BUS_TYPE");
    cmd
}

fn setup_image_and_service(
    root: &Path,
    service: &mut Option<Service>,
    socket: &Path,
) -> Result<(String, (u64, u64, u32))> {
    let image = "localhost/quma-native-owned-fixture:latest".to_owned();
    let rootfs = root.join("observer-root");
    std::fs::create_dir(&rootfs)?;
    let source = root.join("observer.c");
    std::fs::write(&source, OBSERVER)?;
    let deadline = Instant::now() + Duration::from_secs(120);
    let run = |phase: &str, cmd: Command| -> Result<()> {
        let dir = root.join(format!("capture-{phase}"));
        std::fs::create_dir(&dir)?;
        let out = run_owned_command(cmd, deadline, &dir)?;
        require_success(&out, phase)
    };
    let binary = rootfs.join("probe");
    let mut cc = Command::new("cc");
    cc.args(["-O2", "-o"]).arg(&binary).arg(&source);
    run("compile", cc)?;
    let mut ldd = Command::new("ldd");
    ldd.arg(&binary);
    let dir = root.join("capture-ldd");
    std::fs::create_dir(&dir)?;
    let output = run_owned_command(ldd, deadline, &dir)?;
    require_success(&output, "ldd")?;
    let deps = std::fs::read_to_string(output.stdout)?;
    for word in deps.split_whitespace().filter(|word| word.starts_with('/')) {
        let from = Path::new(word);
        let dest = rootfs.join(from.strip_prefix("/")?);
        std::fs::create_dir_all(dest.parent().context("library parent")?)?;
        std::fs::copy(from, dest)?;
    }
    let archive = root.join("observer.tar");
    let mut tar = Command::new("tar");
    tar.arg("-C").arg(&rootfs).arg("-cf").arg(&archive).arg(".");
    run("archive", tar)?;
    let storage = root.join("storage");
    let runroot = root.join("run");
    let tmpdir = root.join("tmp");
    let networks = root.join("networks");
    anyhow::ensure!(
        networks.is_dir(),
        "private network config directory missing"
    );
    let config_path = root.join("containers.conf");
    let mut fixture_config = capture_file(&config_path)?;
    fixture_config.write_all(PRIVATE_CONTAINERS_CONF.as_bytes())?;
    fixture_config.sync_all()?;
    let args = [
        "--remote=false",
        "--root",
        storage.to_str().context("storage")?,
        "--runroot",
        runroot.to_str().context("runroot")?,
        "--tmpdir",
        tmpdir.to_str().context("tmpdir")?,
        "--storage-driver",
        "overlay",
        "--network-config-dir",
        networks.to_str().context("network config directory")?,
        "--events-backend",
        "file",
    ];
    std::fs::create_dir(root.join("tmp"))?;
    let podman = || private_podman_command(&args, &config_path);
    let mut info = podman();
    info.args(["info", "--format", "json"]);
    run("podman-mode", info)?;
    let mut version = podman();
    version.args(["version", "--format", "json"]);
    run("podman-version", version)?;
    let mut import = podman();
    import
        .args(["import", "--change", "CMD [\"/probe\"]"])
        .arg(&archive)
        .arg(&image);
    run("import", import)?;
    let mut cmd = podman();
    cmd.args(["system", "service", "--time=0"])
        .arg(format!("unix://{}", socket.display()))
        .stdout(capture_file(&root.join("service-stdout"))?)
        .stderr(capture_file(&root.join("service-stderr"))?);
    *service = Some(Service(OwnedChild::new(cmd.spawn()?)));
    let deadline = Instant::now() + Duration::from_secs(10);
    while !socket.exists() {
        anyhow::ensure!(
            Instant::now() < deadline,
            "private service readiness timed out"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    let meta = std::fs::symlink_metadata(socket)?;
    anyhow::ensure!(
        meta.file_type().is_socket() && meta.uid() == unsafe { libc::geteuid() },
        "private socket identity invalid"
    );
    Ok((image, (meta.dev(), meta.ino(), meta.uid())))
}

async fn consumer(
    root: &Path,
    dirs: &QumaDirs,
    manager: &ContainerManager,
    image: &str,
    guard: &super::super::PreparationGuard,
    receipt: &Arc<parking_lot::Mutex<Option<String>>>,
    case: NativeCase,
) -> Result<Option<RefusalProof>> {
    let db = Arc::new(parking_lot::Mutex::new(Database::open_in_memory()?));
    let excluded = db
        .lock()
        .insert_mod(None, None, "Excluded", None, "1", "local", None, None)?;
    db.lock().save_groups_atomic(&[(
        "No Headless".into(),
        "no-headless".into(),
        "optional".into(),
        true,
        vec![excluded],
    )])?;
    let hash = format!("{:032x}", xxhash_rust::xxh3::xxh3_128(b"published"));
    db.lock().insert_file(
        excluded,
        "BepInEx/plugins/Excluded.dll",
        Some(&hash),
        Some(9),
    )?;
    let included = db
        .lock()
        .insert_mod(None, None, "Managed", None, "1", "local", None, None)?;
    let managed = b"managed-dependency";
    let hash = format!("{:032x}", xxhash_rust::xxh3::xxh3_128(managed));
    db.lock().insert_file(
        included,
        "EscapeFromTarkov_Data/Managed/Native.dll",
        Some(&hash),
        Some(managed.len() as i64),
    )?;
    for (path, bytes) in [
        ("BepInEx/plugins/Native.dll", b"native-plugin".as_slice()),
        ("BepInEx/patchers/Native.dll", b"native-patcher".as_slice()),
        (
            "SPT_Runtime/user/mods/Native/bundles/native.bundle",
            b"bundle".as_slice(),
        ),
        (
            "SPT_Runtime/user/mods/Native/bundles/second.bundle",
            b"second-boot-bundle".as_slice(),
        ),
        (
            "EscapeFromTarkov_Data/Managed/Native.dll",
            managed.as_slice(),
        ),
        ("BepInEx/plugins/Excluded.dll", b"published".as_slice()),
    ] {
        let dest = dirs.mod_overlay().join(path);
        std::fs::create_dir_all(dest.parent().context("source parent")?)?;
        std::fs::write(dest, bytes)?;
    }
    let config_file = dirs.spt_server.join("BepInEx/config/native.cfg");
    std::fs::create_dir_all(config_file.parent().context("config parent")?)?;
    std::fs::write(&config_file, b"native-default")?;
    // Seed operator-owned private state BEFORE the additive consumer path.
    let wine_dir = dirs.headless_overlay(1).join("wine-prefix");
    let registry = wine_dir.join("user.reg");
    let profile = dirs
        .headless_upper(1)
        .join("SPT_Runtime/user/profiles/native.json");
    let edited = dirs.headless_upper(1).join("BepInEx/config/native.cfg");
    for path in [&registry, &profile, &edited] {
        std::fs::create_dir_all(path.parent().context("private state parent")?)?;
        anyhow::ensure!(
            !path.exists(),
            "private fixture seed already exists: {}",
            path.display()
        );
    }
    let registry_seed: &[u8] = match case {
        NativeCase::TwoBoots => b"native-wine-registry",
        NativeCase::PreparationRefusal => b"native-wine-registry\n[Software\\\\Wine\\\\DllOverrides]\n\"winhttp\"=\"native,builtin\"\n[Software\\\\Microsoft\\\\Windows\\\\CurrentVersion\\\\Internet Settings]\n\"ProxyEnable\"=dword:00000000\n",
    };
    std::fs::write(&registry, registry_seed)?;
    std::fs::write(&profile, b"native-profile-bytes")?;
    std::fs::write(&edited, b"native-user-edit")?;
    let wine_meta = std::fs::metadata(&wine_dir)?;
    let wine_identity = (wine_meta.dev(), wine_meta.ino());
    let private_baseline = [
        (&profile, b"native-profile-bytes".as_slice()),
        (&edited, b"native-user-edit".as_slice()),
    ];
    let shared_baseline = [
        dirs.mod_overlay().join("BepInEx/plugins/Native.dll"),
        dirs.mod_overlay().join("BepInEx/patchers/Native.dll"),
        dirs.mod_overlay().join("BepInEx/plugins/Excluded.dll"),
        dirs.mod_overlay()
            .join("EscapeFromTarkov_Data/Managed/Native.dll"),
        dirs.mod_overlay()
            .join("SPT_Runtime/user/mods/Native/bundles/native.bundle"),
        dirs.mod_overlay()
            .join("SPT_Runtime/user/mods/Native/bundles/second.bundle"),
        config_file,
    ]
    .map(|path| -> Result<_> {
        let bytes = std::fs::read(&path)?;
        Ok((path, bytes))
    })
    .into_iter()
    .collect::<Result<Vec<_>>>()?;
    let mut manifest =
        crate::headless::exclusions::test_support::OwnedManifest::start_with_cold_root(None);
    manifest.set_body(MANIFEST);
    if matches!(case, NativeCase::TwoBoots) {
        manifest.set_second_body(SECOND_MANIFEST);
    }
    let mut config = crate::config::Config::default();
    config.server_host = Some("127.0.0.1".into());
    config.server_port = Some(manifest.port);
    config.save(&dirs.config_path())?;
    let spt = crate::spt::server::SptClient::new(
        "127.0.0.1",
        match case {
            NativeCase::TwoBoots => manifest.port,
            NativeCase::PreparationRefusal => 0, // private loopback has no service on port zero
        },
    )?;
    let fika_cfg = dirs
        .headless_upper(1)
        .join("BepInEx/config/com.fika.core.cfg");
    anyhow::ensure!(!fika_cfg.exists(), "first-boot config already present");
    let mut hc = crate::config::HeadlessConfig::default();
    hc.image = image.into();
    hc.base_udp_port = 9201;
    hc.ntsync = false;
    let result = crate::client::converge::tests::native_create(
        manager,
        dirs,
        &db,
        &config,
        &hc,
        &spt,
        guard.clone(),
    )
    .await;
    let reads = manifest.request_count();
    let joined = manifest.stop_join();
    joined.map_err(|_| anyhow::anyhow!("manifest responder thread panicked"))?;
    let refusal = match case {
        NativeCase::TwoBoots => {
            result?;
            anyhow::ensure!(
                reads == 2,
                "expected exactly two boot inventory reads: {reads}"
            );
            None
        }
        NativeCase::PreparationRefusal => {
            anyhow::ensure!(
                reads == 0,
                "refused endpoint reached healthy manifest: {reads}"
            );
            let error = result
                .err()
                .context("preparation refusal expected after original create")?;
            let proof = prove_pre_cleanup_refusal(
                root, dirs, manager, receipt, guard, &error, &fika_cfg, &wine_dir,
            )
            .await?;
            Some(proof)
        }
    };
    let wine_after = std::fs::metadata(&wine_dir)?;
    anyhow::ensure!(
        (wine_after.dev(), wine_after.ino()) == wine_identity,
        "operator Wine directory identity changed"
    );
    let registry_after = std::fs::read(&registry)?;
    anyhow::ensure!(
        match case {
            NativeCase::TwoBoots => registry_preserves_seed(&registry_after),
            NativeCase::PreparationRefusal => registry_after == registry_seed,
        },
        "operator Wine registry sentinel changed"
    );
    for (path, bytes) in private_baseline {
        anyhow::ensure!(
            std::fs::read(path)? == bytes,
            "private state changed: {}",
            path.display()
        );
    }
    for (path, bytes) in shared_baseline {
        anyhow::ensure!(
            std::fs::read(&path)? == bytes,
            "shared source changed: {}",
            path.display()
        );
    }
    anyhow::ensure!(
        !dirs
            .headless_upper(1)
            .join("BepInEx/plugins/Excluded.dll")
            .exists(),
        "excluded file entered private upper"
    );
    let observation = dirs
        .headless_overlay(1)
        .join("wine-prefix/entrypoint-observation");
    if refusal.is_some() {
        anyhow::ensure!(!observation.exists(), "refused guest entrypoint ran");
        guard.validate(dirs, 1)?;
        return Ok(refusal);
    }
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let info = manager.inspect("fika-headless-1").await?;
        let state = info.state.as_ref().context("missing final native state")?;
        let status = state.status.as_ref().map(AsRef::as_ref);
        if status == Some("exited") {
            anyhow::ensure!(
                state.exit_code == Some(0),
                "final observer exit: {:?}",
                state.exit_code
            );
            anyhow::ensure!(
                std::fs::read(&observation)? == b"complete\ncomplete\n",
                "both boots did not observe complete payload"
            );
            std::fs::write(
                root.join("final-inspect.json"),
                serde_json::to_vec_pretty(&info)?,
            )?;
            break;
        }
        anyhow::ensure!(
            Instant::now() < deadline,
            "final observer did not exit by deadline"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    guard.validate(dirs, 1)?;
    Ok(None)
}

async fn prove_pre_cleanup_refusal(
    root: &Path,
    dirs: &QumaDirs,
    manager: &ContainerManager,
    receipt: &Arc<parking_lot::Mutex<Option<String>>>,
    guard: &super::super::PreparationGuard,
    error: &anyhow::Error,
    fika_cfg: &Path,
    wine_dir: &Path,
) -> Result<RefusalProof> {
    let id = receipt
        .lock()
        .clone()
        .context("refusal before successful create response")?;
    anyhow::ensure!(
        error.chain().any(|cause| cause
            .downcast_ref::<reqwest::Error>()
            .is_some_and(|request| request.is_connect()
                && request.url().is_some_and(|url| {
                    url.scheme() == "https"
                        && url.host_str() == Some("127.0.0.1")
                        && url.port() == Some(0)
                }))),
        "refusal was not a connection failure to private SPT loopback port zero: {error:#}"
    );
    guard.validate(dirs, 1)?;
    let id_error = manager
        .inspect(&id)
        .await
        .err()
        .context("production rollback left original ID")?;
    anyhow::ensure!(
        typed_not_found(&id_error),
        "original ID absence not typed 404: {id_error:#}"
    );
    let name_error = manager
        .inspect("fika-headless-1")
        .await
        .err()
        .context("production rollback left original name")?;
    initial_404_name_absent(&id_error, Err(name_error))?;
    guard.validate(dirs, 1)?;
    let cfg_absent = !fika_cfg.exists();
    let entrypoint_absent = !wine_dir.join("entrypoint-observation").exists()
        && !wine_dir.join("entrypoint-failure").exists();
    let bootstrap_absent = !wine_dir.join("first-observed").exists();
    anyhow::ensure!(
        cfg_absent && entrypoint_absent && bootstrap_absent,
        "refused first boot produced config or guest marker"
    );
    let proof = RefusalProof {
        case: NativeCase::PreparationRefusal,
        original_id: id,
        preparation_error: format!("{error:#}"),
        original_id_404: true,
        original_name_404: true,
        first_boot_config_absent: cfg_absent,
        entrypoint_absent,
        bootstrap_absent,
    };
    let mut evidence = capture_file(&root.join("pre-cleanup-refusal.json"))?;
    serde_json::to_writer_pretty(&mut evidence, &proof)?;
    evidence.sync_all()?;
    Ok(proof)
}

#[test]
fn ordinary_parent_cannot_reap_namespace_descendants() {
    let root = tempfile::tempdir().unwrap();
    let meta = std::fs::metadata(root.path()).unwrap();
    let proof = Provenance {
        root: root.path().to_owned(),
        root_dev: meta.dev(),
        root_ino: meta.ino(),
        parent_pid_ns: namespace("pid").unwrap(),
        parent_mount_ns: namespace("mnt").unwrap(),
        parent_net_ns: namespace("net").unwrap(),
    };
    let mut file = capture_file(&root.path().join("namespace-provenance.json")).unwrap();
    serde_json::to_writer(&mut file, &proof).unwrap();
    file.sync_all().unwrap();
    assert!(parent_handles().is_err());
    // No inherited kernel handles means no call into signal-all, regardless of JSON.
    let fake = File::open(root.path().join("namespace-provenance.json")).unwrap();
    assert!(namespace_kind(&fake, libc::CLONE_NEWPID).is_err());
}

#[test]
fn private_podman_args_and_file_locks_never_select_ambient_remote() {
    assert_eq!(PRIVATE_CONTAINERS_CONF,
        "[engine]\nlock_type = \"file\"\ncgroup_manager = \"cgroupfs\"\nconmon_cgroup = \"none\"\n[containers]\ncgroups = \"disabled\"\n");
    let config = Path::new("/fixture-only/containers.conf");
    let cmd = private_podman_command(
        &[
            "--remote=false",
            "--root",
            "/fixture-only/storage",
            "--runroot",
            "/fixture-only/run",
            "--tmpdir",
            "/fixture-only/tmp",
            "--network-config-dir",
            "/fixture-only/networks",
        ],
        config,
    );
    assert!(cmd
        .get_args()
        .next()
        .is_some_and(|arg| arg == "--remote=false"));
    let env: std::collections::BTreeMap<_, _> = cmd.get_envs().collect();
    assert_eq!(
        env.get(&std::ffi::OsStr::new("CONTAINERS_CONF")),
        Some(&Some(config.as_os_str()))
    );
    for key in [
        "CONTAINERS_CONF_OVERRIDE",
        "CONTAINERS_STORAGE_CONF",
        "CONTAINER_HOST",
        "CONTAINER_CONNECTION",
        "CONTAINER_SSHKEY",
        "PODMAN_HOST",
        "DOCKER_HOST",
        "DBUS_SESSION_BUS_ADDRESS",
        "DBUS_SYSTEM_BUS_ADDRESS",
        "DBUS_STARTER_ADDRESS",
        "DBUS_STARTER_BUS_TYPE",
    ] {
        assert_eq!(
            env.get(&std::ffi::OsStr::new(key)),
            Some(&None),
            "ambient {key} not removed"
        );
    }
}

#[test]
fn pinned_socket_refuses_replacement_close_and_wrong_peer() {
    use std::os::unix::{fs::symlink, net::UnixListener};
    let dir = tempfile::tempdir().unwrap();
    let canonical = dir.path().join("original.sock");
    let hidden = dir.path().join("renamed-original.sock");
    let foreign = dir.path().join("foreign.sock");
    let original_listener = UnixListener::bind(&canonical).unwrap();
    let foreign_listener = UnixListener::bind(&foreign).unwrap();
    let pid = std::process::id();
    let meta = std::fs::symlink_metadata(&canonical).unwrap();
    let original = (meta.dev(), meta.ino(), meta.uid());
    let mut pin = PinnedSocket::pin(&canonical, original, pid).unwrap();
    assert!(
        PinnedSocket::pin(&canonical, original, pid + 1).is_err(),
        "mismatched peer accepted"
    );
    assert!(
        PinnedSocket::pin(&canonical, (original.0, original.1 + 1, original.2), pid).is_err(),
        "foreign FD inode accepted against original capture"
    );
    std::fs::rename(&canonical, &hidden).unwrap();
    symlink(&foreign, &canonical).unwrap();
    assert!(
        UnixStream::connect(&canonical).is_ok(),
        "foreign listener not reachable by mutable path"
    );
    pin.validate_peer(pid).unwrap(); // held inode still reaches original listener
                                     // Parallel fork-based fixtures can temporarily inherit the listener FD.
                                     // Shutdown makes the endpoint unavailable even while an inherited FD lives.
    assert_eq!(
        unsafe { libc::shutdown(original_listener.as_raw_fd(), libc::SHUT_RDWR) },
        0,
        "shutdown original listener: {}",
        std::io::Error::last_os_error()
    );
    drop(original_listener);
    assert!(
        pin.validate_peer(pid).is_err(),
        "unavailable original redirected to foreign listener"
    );
    pin.file = File::open(dir.path()).unwrap();
    assert!(
        pin.validate_peer(pid).is_err(),
        "wrong pinned FD inode accepted"
    );
    drop(foreign_listener);
}

fn exercise_private_bind_primitives(root: &Path, parent: &ParentNamespaces) -> Result<()> {
    confined(root, parent, true)?;
    prove_private_devpts_gid5(root, parent)?;
    bring_up_private_loopback(root, parent)?;
    let mut lock = OwnedRunAlias::new(root)?;
    lock.bind(root, parent)?;
    anyhow::ensure!(
        mount_entries()?
            .iter()
            .any(|entry| entry.point == Path::new("/run")
                && entry.root == lock.proof.root
                && Some(entry.id) == lock.alias_id),
        "owned /run mount ID not observed"
    );
    let extra_run = Path::new("/run/extra-test-mount");
    std::fs::create_dir(extra_run)?;
    syscall_mount(extra_run, extra_run)?;
    anyhow::ensure!(
        lock.verify().is_err(),
        "new subordinate /run mount accepted"
    );
    syscall_unmount(extra_run)?;
    lock.verify()?;
    let overlay = root.join("storage/overlay");
    std::fs::create_dir_all(&overlay)?;
    let storage_handle = File::open(root.join("storage"))?;
    let overlay_handle = File::open(&overlay)?;
    let proof = bind_proof(&overlay)?;
    syscall_mount(&overlay, &overlay)?;
    let extra = root.join("unexpected-mount");
    std::fs::create_dir(&extra)?;
    syscall_mount(&extra, &extra)?;
    anyhow::ensure!(
        cleanup_storage_bind(root, &storage_handle, &overlay_handle, &proof).is_err(),
        "extra fixture mount incorrectly qualified for cleanup"
    );
    syscall_unmount(&extra)?; // only this test-owned, exact known bind
    cleanup_storage_bind(root, &storage_handle, &overlay_handle, &proof)?;
    lock.unmount_after_quiescence()?;
    anyhow::ensure!(mount_absent(root)?, "private proof mount leaked");
    Ok(())
}

#[test]
fn namespace_proof_only_entry() {
    let Some(root) = std::env::var_os("QUMA_NATIVE_PROOF_ONLY") else {
        return;
    };
    let root = PathBuf::from(root);
    match std::env::var("QUMA_NATIVE_PROOF_MODE").unwrap().as_str() {
        "genuine" => {
            let parent = parent_handles().unwrap();
            exercise_private_bind_primitives(&root, &parent).unwrap();
        }
        "missing" => assert!(parent_handles().is_err(), "forged JSON alone granted proof"),
        "shared" | "host-net" => {
            let parent = parent_handles().unwrap();
            assert!(
                confined(&root, &parent, true).is_err(),
                "PID1 with original mount/network namespace granted proof"
            );
        }
        mode => panic!("unexpected proof-only mode {mode}"),
    }
    // This helper intentionally neither creates Podman nor invokes kill(-1).
}

#[test]
fn namespace_kernel_proof_controls() {
    let root = tempfile::tempdir().unwrap();
    let meta = std::fs::metadata(root.path()).unwrap();
    let proof = Provenance {
        root: root.path().to_owned(),
        root_dev: meta.dev(),
        root_ino: meta.ino(),
        parent_pid_ns: "forged-json".into(),
        parent_mount_ns: "forged-json".into(),
        parent_net_ns: "forged-json".into(),
    };
    serde_json::to_writer(
        capture_file(&root.path().join("namespace-provenance.json")).unwrap(),
        &proof,
    )
    .unwrap();
    let parent_ns = [
        File::open("/proc/self/ns/pid").unwrap(),
        File::open("/proc/self/ns/mnt").unwrap(),
        File::open("/proc/self/ns/user").unwrap(),
        File::open("/proc/self/ns/net").unwrap(),
    ];
    let inherited = parent_ns.each_ref().map(AsRawFd::as_raw_fd);
    for (mode, mount, net) in [
        ("genuine", true, true),
        ("missing", true, true),
        ("shared", false, true),
        ("host-net", true, false),
    ] {
        let mut cmd = Command::new("unshare");
        cmd.args([
            "--user",
            "--map-auto",
            "--map-root-user",
            "--setgroups=allow",
        ]);
        if mount {
            cmd.arg("--mount");
        }
        cmd.args(["--pid", "--fork"]);
        if net {
            cmd.arg("--net");
        }
        if mount {
            cmd.args(["--mount-proc", "--propagation", "private"]);
        }
        cmd.arg("--")
            .arg(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "headless::exclusions::native_tests::native_owned::namespace_proof_only_entry",
                "--nocapture",
            ])
            .env("QUMA_NATIVE_PROOF_ONLY", root.path())
            .env("QUMA_NATIVE_PROOF_MODE", mode);
        if mode != "missing" {
            cmd.env(
                "QUMA_NATIVE_PARENT_NS_FDS",
                format!(
                    "{},{},{},{}",
                    inherited[0], inherited[1], inherited[2], inherited[3]
                ),
            );
            unsafe {
                cmd.pre_exec(move || {
                    for fd in inherited {
                        let flags = libc::fcntl(fd, libc::F_GETFD);
                        if flags < 0
                            || libc::fcntl(fd, libc::F_SETFD, flags & !libc::FD_CLOEXEC) < 0
                        {
                            return Err(std::io::Error::last_os_error());
                        }
                    }
                    Ok(())
                });
            }
        } else {
            cmd.env_remove("QUMA_NATIVE_PARENT_NS_FDS");
        }
        let status = cmd.status().unwrap();
        assert!(
            status.success(),
            "proof-only mode {mode} failed: {status:?}"
        );
    }
}

const OBSERVER: &str = r#"
#include <fcntl.h>
#include <unistd.h>
#include <string.h>
#include <sys/stat.h>
#include <signal.h>
static int match(const char *path, const char *want) {
    char buf[128]; int fd=open(path,O_RDONLY); if(fd<0)return 0;
    ssize_t n=read(fd,buf,sizeof(buf)); close(fd);
    return n==(ssize_t)strlen(want) && !memcmp(buf,want,n);
}
static int prefix(const char *path, const char *want) {
    char buf[128]; size_t len=strlen(want); int fd=open(path,O_RDONLY); if(fd<0)return 0;
    ssize_t n=read(fd,buf,len); close(fd);
    return n==(ssize_t)len && !memcmp(buf,want,len);
}
int main(void) {
    int second_boot=access("/.wine/first-observed",F_OK)==0;
    const char *failed=0;
#define CHECK(path, condition) do { if(!failed && !(condition))failed=(path); } while(0)
    CHECK("/opt/tarkov/BepInEx/plugins/Native.dll",match("/opt/tarkov/BepInEx/plugins/Native.dll","native-plugin"));
    CHECK("/opt/tarkov/BepInEx/patchers/Native.dll",match("/opt/tarkov/BepInEx/patchers/Native.dll","native-patcher"));
    CHECK("/opt/tarkov/BepInEx/config/native.cfg",match("/opt/tarkov/BepInEx/config/native.cfg","native-user-edit"));
    CHECK("/opt/tarkov/SPT_Runtime/user/profiles/native.json",match("/opt/tarkov/SPT_Runtime/user/profiles/native.json","native-profile-bytes"));
    CHECK("/.wine/user.reg",prefix("/.wine/user.reg","native-wine-registry"));
    CHECK("/opt/tarkov/EscapeFromTarkov_Data/Managed/Native.dll",match("/opt/tarkov/EscapeFromTarkov_Data/Managed/Native.dll","managed-dependency"));
    CHECK("/opt/tarkov/SPT_Runtime/user/cache/bundles/A57B32FD/native.bundle",match("/opt/tarkov/SPT_Runtime/user/cache/bundles/A57B32FD/native.bundle","bundle"));
    CHECK("/opt/tarkov/SPT_Runtime/user/cache/bundles/F3545880/second.bundle",second_boot ? match("/opt/tarkov/SPT_Runtime/user/cache/bundles/F3545880/second.bundle","second-boot-bundle") : access("/opt/tarkov/SPT_Runtime/user/cache/bundles/F3545880/second.bundle",F_OK)!=0);
    CHECK("/opt/tarkov/BepInEx/plugins/Excluded.dll",access("/opt/tarkov/BepInEx/plugins/Excluded.dll",F_OK)!=0);
    int complete=failed==0;
    if(failed) {
        int log=open("/.wine/entrypoint-failure",O_WRONLY|O_CREAT|O_TRUNC,0600);
        if(log>=0) { write(log,failed,strlen(failed)); write(log,"\n",1); fsync(log); close(log); }
    }
    int fd=open("/.wine/entrypoint-observation",O_WRONLY|O_CREAT|O_APPEND,0600);
    if(fd<0)return 2;
    write(fd,complete?"complete\n":"incomplete\n",complete?9:11); fsync(fd); close(fd);
    if(!complete)return 3;
    if(!second_boot) {
        int first=open("/.wine/first-observed",O_WRONLY|O_CREAT|O_EXCL,0600);
        if(first<0)return 4;
        close(first);
        int cfg=open("/opt/tarkov/BepInEx/config/com.fika.core.cfg",O_WRONLY|O_CREAT|O_TRUNC,0600);
        if(cfg<0)return 5;
        const char *seed="[Network]\nUDP Port = 0\n";
        write(cfg,seed,strlen(seed)); fsync(cfg); close(cfg);
        for(;;)pause();
    }
    int cfg=open("/opt/tarkov/BepInEx/config/com.fika.core.cfg",O_RDONLY);
    if(cfg<0)return 6;
    char config[4096]; ssize_t n=read(cfg,config,sizeof(config)-1); close(cfg);
    if(n<0)return 6;
    config[n]=0;
    return strstr(config,"UDP Port = 9201")?0:6;
}
"#;
