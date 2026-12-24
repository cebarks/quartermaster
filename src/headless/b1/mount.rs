use std::{
    fs,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    process::{Command, Output},
    thread,
    time::{Duration, Instant},
};

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};

use super::*;
use crate::overlay::require_no_mounts;

#[cfg(test)]
mod real_fuse_tests;
#[cfg(test)]
mod synthetic;
#[cfg(test)]
mod tests;
#[cfg(test)]
pub(crate) fn enable_synthetic(dirs: &QumaDirs) -> anyhow::Result<()> {
    synthetic::enable(dirs)
}
#[cfg(test)]
pub(crate) fn disable_synthetic(dirs: &QumaDirs) {
    synthetic::disable(dirs)
}
#[cfg(test)]
pub(crate) fn replace_synthetic_helper(dirs: &QumaDirs, index: u32) -> anyhow::Result<()> {
    synthetic::replace_helper(dirs, index)
}

const READY_TIMEOUT: Duration = Duration::from_secs(5);
const POLL_INTERVAL: Duration = Duration::from_millis(50);

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct Mount {
    pub generation: String,
    pub nonce: String,
    pub target: PathBuf,
    pub unit: String,
    pub argv: Vec<String>,
    pub upper: PathBuf,
    pub work: PathBuf,
    pub lower: Vec<PathBuf>,
    process_start: u64,
    mount_id: u64,
    mount_namespace: u64,
    fuse_fd: String,
}

#[cfg(test)]
impl Mount {
    fn synthetic(
        generation: String,
        nonce: String,
        target: PathBuf,
        upper: PathBuf,
        work: PathBuf,
        lower: Vec<PathBuf>,
        index: u32,
    ) -> Self {
        Self {
            generation,
            nonce: nonce.clone(),
            target,
            unit: format!("quma-headless-b1-{index}-{nonce}"),
            argv: Vec::new(),
            upper,
            work,
            lower,
            process_start: 1,
            mount_id: 1,
            mount_namespace: 1,
            fuse_fd: "synthetic".into(),
        }
    }
}

pub(crate) fn attach(dirs: &QumaDirs, base: &Path, v: &View, g: &Generation) -> Result<Mount> {
    #[cfg(test)]
    if synthetic::enabled(dirs) {
        return synthetic::attach(dirs, base, v, g);
    }
    if dirs.is_legacy()
        || v.index == 0
        || base != dirs.headless_base.as_path()
        || !valid_token(&g.id)
    {
        bail!("B1 mounts require a nested headless base and valid generation ID");
    }
    ensure_user_manager()?;
    let target = dirs.headless_runtime(v.index);
    let upper = upper(dirs, v.index);
    let work = work(dirs, v.index);
    let generation_tree = tree(dirs, &g.id);
    let requested = v.pending.as_ref().or(v.selected.as_ref());
    if requested.is_none_or(|pin| pin.id != g.id) {
        bail!("B1 mount target is not pinned by the client view");
    }
    for path in [
        &target,
        &upper,
        &work,
        &generation_tree,
        &base.to_path_buf(),
    ] {
        require_real_directory(path)?;
    }
    require_same_device(&upper, &work)?;
    require_disjoint(&[&target, &upper, &work, &generation_tree, base])?;
    if mountinfo_contains(&fs::read("/proc/self/mountinfo")?, &target) {
        bail!("B1 mount target is already mounted");
    }
    if fs::read_dir(&target)?.next().is_some() {
        bail!("B1 mount target is not empty");
    }

    let lower = vec![generation_tree, base.to_owned()];
    let lower_arg = ordered_lowerdir(&lower[0], &lower[1])?;
    let uid = unsafe { libc::getuid() };
    let gid = unsafe { libc::getgid() };
    let opts = format!(
        "lowerdir={lower_arg},upperdir={},workdir={},squash_to_uid={uid},squash_to_gid={gid}",
        upper.display(),
        work.display()
    );
    let argv = vec![
        helper_path()?,
        "-f".to_owned(),
        "-o".to_owned(),
        opts,
        target.to_string_lossy().into_owned(),
    ];
    let nonce = token();
    let unit = format!("quma-headless-b1-{}-{nonce}", v.index);
    let mut mount = Mount {
        generation: g.id.clone(),
        nonce,
        target,
        unit: unit.clone(),
        argv,
        upper,
        work,
        lower,
        process_start: 0,
        mount_id: 0,
        mount_namespace: 0,
        fuse_fd: String::new(),
    };
    let unit_arg = format!("--unit={unit}");
    let output = Command::new("systemd-run")
        .args([
            "--user",
            "--quiet",
            "--collect",
            unit_arg.as_str(),
            "--property=Type=exec",
            "--property=Restart=no",
            "--property=KillMode=control-group",
            "--",
        ])
        .args(&mount.argv)
        .output()
        .context("failed to submit the B1 helper to the systemd user manager")?;
    require_success(&output, "systemd-run for B1 mount helper")?;

    let deadline = Instant::now() + READY_TIMEOUT;
    loop {
        match prove_runtime(&mount) {
            Ok(proof) => {
                mount.process_start = proof.process_start;
                mount.mount_id = proof.mount_id;
                mount.mount_namespace = proof.mount_namespace;
                mount.fuse_fd = proof.fuse_fd;
                return Ok(mount);
            }
            Err(error) if Instant::now() < deadline => {
                let _ = error;
                thread::sleep(POLL_INTERVAL);
            }
            Err(error) => {
                return Err(error).context("B1 FUSE helper did not reach proven readiness")
            }
        }
    }
}

fn verify_receipt(dirs: &QumaDirs, base: &Path, v: &View, m: &Mount) -> Result<()> {
    if dirs.is_legacy()
        || base != dirs.headless_base.as_path()
        || m.target != dirs.headless_runtime(v.index)
        || !valid_token(&m.generation)
        || !valid_token(&m.nonce)
        || m.process_start == 0
        || m.mount_id == 0
        || m.mount_namespace == 0
        || m.fuse_fd.is_empty()
    {
        bail!("B1 mount identity does not match its client");
    }
    if !v
        .pending
        .iter()
        .chain(&v.selected)
        .any(|pin| pin.id == m.generation)
    {
        bail!("B1 mount does not match the pending or selected generation");
    }
    let generation_tree = tree(dirs, &m.generation);
    if m.lower.len() != 2
        || m.lower[0] != generation_tree
        || m.lower[1].as_path() != base
        || m.upper != upper(dirs, v.index)
        || m.work != work(dirs, v.index)
        || m.unit != format!("quma-headless-b1-{}-{}", v.index, m.nonce)
        || m.argv != expected_argv(dirs, m)?
    {
        bail!("B1 mount backing differs from its durable receipt");
    }
    Ok(())
}

pub(crate) fn verify(dirs: &QumaDirs, base: &Path, v: &View, m: &Mount) -> Result<()> {
    verify_receipt(dirs, base, v, m)?;
    #[cfg(test)]
    if synthetic::enabled(dirs) {
        return synthetic::verify(dirs, base, v, m);
    }
    let proof = prove_runtime(m)?;
    if proof.process_start != m.process_start
        || proof.mount_id != m.mount_id
        || proof.mount_namespace != m.mount_namespace
        || proof.fuse_fd != m.fuse_fd
    {
        bail!("B1 mount helper or connection identity changed");
    }
    Ok(())
}

pub(crate) fn detach_or_verify_absent(
    dirs: &QumaDirs,
    base: &Path,
    v: &View,
    m: &Mount,
) -> Result<()> {
    verify_receipt(dirs, base, v, m)?;
    // Absence is an independent proof, never a fallback that ignores a failed
    // live-helper identity check. Otherwise require the normal exact detach.
    if unmounted(dirs, v.index).is_err() {
        detach(dirs, base, v, m)?;
    }
    unmounted(dirs, v.index)
}

pub(crate) fn detach(dirs: &QumaDirs, base: &Path, v: &View, m: &Mount) -> Result<()> {
    #[cfg(test)]
    if synthetic::enabled(dirs) {
        return synthetic::detach(dirs, base, v, m);
    }
    verify(dirs, base, v, m)?;
    let output = Command::new("fusermount3")
        .args(["-u"])
        .arg(&m.target)
        .output()
        .context("failed to request normal B1 unmount")?;
    require_success(&output, "fusermount3 -u")?;
    let output = Command::new("systemctl")
        .args(["--user", "stop", &m.unit])
        .output()
        .context("failed to stop the B1 user service after unmount")?;
    if !output.status.success() && unmounted(dirs, v.index).is_err() {
        require_success(&output, "systemctl --user stop")?;
    }
    let deadline = Instant::now() + READY_TIMEOUT;
    loop {
        if unmounted(dirs, v.index).is_ok() {
            return Ok(());
        }
        if Instant::now() >= deadline {
            bail!("B1 helper or mount remains after normal unmount; custody retained");
        }
        thread::sleep(POLL_INTERVAL);
    }
}

pub(crate) fn unmounted(dirs: &QumaDirs, index: u32) -> Result<()> {
    #[cfg(test)]
    if synthetic::enabled(dirs) {
        return synthetic::unmounted(dirs, index);
    }
    if dirs.is_legacy() || index == 0 {
        bail!("B1 mounts require the nested headless layout");
    }
    let target = dirs.headless_runtime(index);
    require_no_mounts(&fs::read("/proc/self/mountinfo")?, &target)?;
    if let Some(view) = read_view(dirs, index)? {
        if let Some(mount) = view.mount.as_ref() {
            verify_receipt(dirs, &dirs.headless_base, &view, mount)?;
        }
    }
    // A successful empty census proves collected/rebooted transient units absent,
    // without treating a failed `show` request as an inactive service.
    let pattern = format!("quma-headless-b1-{index}-*.service");
    let output = Command::new("systemctl")
        .args([
            "--user",
            "list-units",
            "--all",
            "--type=service",
            "--plain",
            "--no-legend",
            &pattern,
        ])
        .output()
        .context("cannot enumerate B1 helper services")?;
    require_success(&output, "systemctl --user list-units B1 helpers")?;
    if !String::from_utf8_lossy(&output.stdout).trim().is_empty() {
        bail!("B1 client has a helper service that is not recorded as stopped");
    }
    Ok(())
}

fn ensure_user_manager() -> Result<()> {
    let output = Command::new("systemctl")
        .args(["--user", "show-environment"])
        .output()
        .context(
            "systemd user manager unavailable; B1 requires a persistent user service manager",
        )?;
    require_success(&output, "systemctl --user show-environment")?;
    let uid = unsafe { libc::getuid() };
    let output = Command::new("loginctl")
        .args([
            "show-user",
            &uid.to_string(),
            "--property=Linger",
            "--value",
        ])
        .output()
        .context("cannot verify persistent systemd user-manager lifetime")?;
    require_success(&output, "loginctl show-user")?;
    if String::from_utf8_lossy(&output.stdout).trim() != "yes" {
        bail!("B1 requires an already persistent systemd user manager (linger must be enabled by the operator)");
    }
    Ok(())
}

fn expected_argv(_dirs: &QumaDirs, m: &Mount) -> Result<Vec<String>> {
    #[cfg(test)]
    if synthetic::enabled(_dirs) {
        return Ok(Vec::new());
    }
    let lower = ordered_lowerdir(&m.lower[0], &m.lower[1])?;
    let uid = unsafe { libc::getuid() };
    let gid = unsafe { libc::getgid() };
    Ok(vec![
        helper_path()?,
        "-f".to_owned(),
        "-o".to_owned(),
        format!(
            "lowerdir={lower},upperdir={},workdir={},squash_to_uid={uid},squash_to_gid={gid}",
            m.upper.display(),
            m.work.display()
        ),
        m.target.to_string_lossy().into_owned(),
    ])
}

fn require_success(output: &Output, operation: &str) -> Result<()> {
    if !output.status.success() {
        bail!(
            "{operation} failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(())
}

struct RuntimeProof {
    process_start: u64,
    mount_id: u64,
    mount_namespace: u64,
    fuse_fd: String,
}

fn prove_runtime(m: &Mount) -> Result<RuntimeProof> {
    let output = Command::new("systemctl")
        .args([
            "--user",
            "show",
            &m.unit,
            "--property=ActiveState",
            "--property=MainPID",
        ])
        .output()
        .context("cannot inspect B1 helper service")?;
    require_success(&output, "systemctl --user show B1 helper")?;
    let fields = std::str::from_utf8(&output.stdout)?;
    if !fields.lines().any(|line| line == "ActiveState=active") {
        bail!("B1 helper service is not active");
    }
    let pid: u32 = fields
        .lines()
        .find_map(|line| line.strip_prefix("MainPID="))
        .context("missing MainPID")?
        .parse()
        .context("B1 helper has no main process")?;
    if pid == 0 {
        bail!("B1 helper has no main process");
    }
    let proc_root = PathBuf::from(format!("/proc/{pid}"));
    let cmdline = fs::read(proc_root.join("cmdline")).context("B1 helper process disappeared")?;
    let actual: Vec<_> = cmdline
        .split(|byte| *byte == 0)
        .filter(|part| !part.is_empty())
        .map(|part| String::from_utf8_lossy(part).into_owned())
        .collect();
    if actual != m.argv {
        bail!("B1 helper command line does not match the recorded invocation");
    }
    let process_start = proc_start_time(&fs::read_to_string(proc_root.join("stat"))?)?;
    let process_ns = fs::metadata(proc_root.join("ns/mnt"))?.ino();
    let caller_ns = fs::metadata("/proc/self/ns/mnt")?.ino();
    if process_ns != caller_ns {
        bail!("B1 helper is outside the caller's mount namespace");
    }
    let fuse_fd = find_fuse_fd(&proc_root.join("fd"))?;
    let mounts = fs::read("/proc/self/mountinfo").context("cannot read mountinfo")?;
    let mount_id = find_fuse_mount_id(&mounts, &m.target)?;
    Ok(RuntimeProof {
        process_start,
        mount_id,
        mount_namespace: process_ns,
        fuse_fd,
    })
}

fn helper_path() -> Result<String> {
    for path in ["/usr/bin/fuse-overlayfs", "/usr/local/bin/fuse-overlayfs"] {
        if Path::new(path).is_file() {
            return Ok(path.to_owned());
        }
    }
    bail!("fuse-overlayfs not found in a supported system directory")
}

fn proc_start_time(stat: &str) -> Result<u64> {
    let (_, rest) = stat.rsplit_once(") ").context("malformed proc stat")?;
    rest.split_whitespace()
        .nth(19)
        .context("proc stat lacks start time")?
        .parse()
        .context("invalid proc start time")
}

fn find_fuse_fd(fd_dir: &Path) -> Result<String> {
    for entry in fs::read_dir(fd_dir).context("cannot inspect B1 helper descriptors")? {
        let entry = entry?;
        let descriptor = entry.file_name().to_string_lossy().into_owned();
        let target = fs::read_link(entry.path())?;
        if target == Path::new("/dev/fuse") {
            let metadata = fs::metadata(entry.path())?;
            return Ok(format!(
                "{descriptor}:{}:{}",
                metadata.dev(),
                metadata.ino()
            ));
        }
    }
    bail!("B1 helper has no verified FUSE connection descriptor")
}

fn require_real_directory(path: &Path) -> Result<()> {
    let absolute =
        fs::canonicalize(path).with_context(|| format!("missing mount path {}", path.display()))?;
    if absolute != path || !fs::symlink_metadata(path)?.is_dir() {
        bail!("aliased or non-directory B1 mount path: {}", path.display());
    }
    let mut current = PathBuf::new();
    for component in path.components() {
        current.push(component);
        if fs::symlink_metadata(&current)?.file_type().is_symlink() {
            bail!("symlinked B1 mount path ancestor: {}", current.display());
        }
    }
    Ok(())
}

fn require_same_device(left: &Path, right: &Path) -> Result<()> {
    if fs::metadata(left)?.dev() != fs::metadata(right)?.dev() {
        bail!("B1 upper and work directories must share a filesystem");
    }
    Ok(())
}

fn require_disjoint(paths: &[&Path]) -> Result<()> {
    for (index, left) in paths.iter().enumerate() {
        for right in paths.iter().skip(index + 1) {
            if left.starts_with(right) || right.starts_with(left) {
                bail!("overlapping B1 mount roots");
            }
        }
    }
    Ok(())
}

fn validate_option_path(path: &Path) -> Result<()> {
    let text = path.to_str().context("B1 mount path is not UTF-8")?;
    if !path.is_absolute() || text.bytes().any(|b| matches!(b, b':' | b',' | b'\\' | 0)) {
        bail!("B1 mount path contains unsupported overlay option syntax");
    }
    Ok(())
}

fn ordered_lowerdir(generation: &Path, game: &Path) -> Result<String> {
    validate_option_path(generation)?;
    validate_option_path(game)?;
    Ok(format!("{}:{}", generation.display(), game.display()))
}

/// A matching Podman bind request is not evidence that the running process
/// sees the FUSE root rather than the underlying host directory.
pub(crate) fn verify_container_view(
    dirs: &QumaDirs,
    mount: &Mount,
    pid: Option<i64>,
) -> Result<()> {
    #[cfg(test)]
    if synthetic::enabled(dirs) {
        return Ok(());
    }
    ensure!(
        mount.target.starts_with(&dirs.root),
        "unexpected runtime root"
    );
    let pid = pid
        .filter(|pid| *pid > 0)
        .context("missing running container PID")?;
    let proc = PathBuf::from(format!("/proc/{pid}"));
    let table = fs::read(proc.join("mountinfo"))?;
    verify_bound_root(&table, &mount.target, &proc.join("root/opt/tarkov"))
}

fn verify_bound_root(table: &[u8], runtime: &Path, container: &Path) -> Result<()> {
    find_fuse_mount_id(table, Path::new("/opt/tarkov"))?;
    let host = fs::metadata(runtime)?;
    let bound = fs::metadata(container)?;
    ensure!(
        host.is_dir() && (host.dev(), host.ino()) == (bound.dev(), bound.ino()),
        "container does not see the selected runtime mount"
    );
    Ok(())
}

fn mountinfo_contains(bytes: &[u8], target: &Path) -> bool {
    find_fuse_mount_id(bytes, target).is_ok()
}

fn find_fuse_mount_id(bytes: &[u8], target: &Path) -> Result<u64> {
    let expected = target.as_os_str().as_encoded_bytes();
    for line in bytes.split(|byte| *byte == b'\n') {
        let Some(separator) = line.windows(3).position(|bytes| bytes == b" - ") else {
            continue;
        };
        let (left, separator_and_right) = line.split_at(separator);
        let right = &separator_and_right[3..];
        let fields: Vec<_> = left
            .split(|byte| byte.is_ascii_whitespace())
            .filter(|f| !f.is_empty())
            .collect();
        let after: Vec<_> = right
            .split(|byte| byte.is_ascii_whitespace())
            .filter(|f| !f.is_empty())
            .collect();
        if fields.len() < 6 || after.len() < 2 || after[0] != b"fuse.fuse-overlayfs" {
            continue;
        }
        if decode_mount_path(fields[4]).as_deref() == Some(expected) {
            return String::from_utf8_lossy(fields[0])
                .parse()
                .context("invalid FUSE mount id");
        }
    }
    bail!(
        "no exact fuse-overlayfs mount exists at {}",
        target.display()
    )
}

fn decode_mount_path(encoded: &[u8]) -> Option<Vec<u8>> {
    let mut decoded = Vec::with_capacity(encoded.len());
    let mut index = 0;
    while index < encoded.len() {
        if encoded[index] != b'\\' {
            decoded.push(encoded[index]);
            index += 1;
            continue;
        }
        let digits = encoded.get(index + 1..index + 4)?;
        if !digits.iter().all(|byte| (b'0'..=b'7').contains(byte)) {
            return None;
        }
        let value = digits
            .iter()
            .fold(0u16, |value, digit| value * 8 + u16::from(digit - b'0'));
        if value == 0 || value > u16::from(u8::MAX) {
            return None;
        }
        decoded.push(value as u8);
        index += 4;
    }
    Some(decoded)
}
