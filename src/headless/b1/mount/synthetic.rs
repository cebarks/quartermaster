//! Explicit test-only filesystem projection backend. It is never selected in production.
use super::*;
use anyhow::{ensure, Result};
use std::{
    fs,
    path::PathBuf,
    sync::{Mutex, OnceLock},
};

type Roots = std::collections::HashSet<PathBuf>;
static ROOT: OnceLock<Mutex<Roots>> = OnceLock::new();
fn root() -> &'static Mutex<Roots> {
    ROOT.get_or_init(Default::default)
}
pub(super) fn enable(dirs: &QumaDirs) -> Result<()> {
    ensure!(
        dirs.root.starts_with(std::env::temp_dir()) && dirs.root != std::env::temp_dir(),
        "fixture must be temporary"
    );
    ensure!(
        root().lock().unwrap().insert(dirs.root.clone()),
        "fixture already registered"
    );
    Ok(())
}
pub(super) fn disable(dirs: &QumaDirs) {
    root().lock().unwrap().remove(&dirs.root);
}
pub(super) fn enabled(dirs: &QumaDirs) -> bool {
    root().lock().unwrap().contains(&dirs.root)
}

pub(super) fn attach(dirs: &QumaDirs, base: &Path, v: &View, g: &Generation) -> Result<Mount> {
    ensure!(
        enabled(dirs)
            && base == dirs.headless_base
            && v.pending.iter().chain(&v.selected).any(|p| p.id == g.id),
        "synthetic mount is not explicitly enabled for this fixture and pin"
    );
    let target = dirs.headless_runtime(v.index);
    ensure!(
        fs::read_dir(&target)?.next().is_none(),
        "synthetic mount target is not empty"
    );
    overlay(base, &target)?;
    overlay(&tree(dirs, &g.id), &target)?;
    overlay(&upper(dirs, v.index), &target)?;
    let mount = Mount::synthetic(
        g.id.clone(),
        token(),
        target,
        upper(dirs, v.index),
        work(dirs, v.index),
        vec![tree(dirs, &g.id), base.to_owned()],
        v.index,
    );
    Ok(mount)
}
pub(super) fn verify(dirs: &QumaDirs, base: &Path, v: &View, m: &Mount) -> Result<()> {
    ensure!(
        enabled(dirs)
            && m.target == dirs.headless_runtime(v.index)
            && m.lower == vec![tree(dirs, &m.generation), base.to_owned()]
            && m.upper == upper(dirs, v.index),
        "synthetic mount receipt mismatch"
    );
    ensure!(m.target.is_dir(), "synthetic merged view is absent");
    Ok(())
}
pub(super) fn detach(dirs: &QumaDirs, base: &Path, v: &View, m: &Mount) -> Result<()> {
    verify(dirs, base, v, m)?;
    for child in fs::read_dir(&m.target)? {
        let child = child?;
        if child.file_type()?.is_dir() {
            fs::remove_dir_all(child.path())?;
        } else {
            fs::remove_file(child.path())?;
        }
    }
    Ok(())
}
pub(super) fn unmounted(dirs: &QumaDirs, index: u32) -> Result<()> {
    ensure!(enabled(dirs), "synthetic backend is not enabled");
    let target = dirs.headless_runtime(index);
    ensure!(
        fs::read_dir(target)?.next().is_none(),
        "synthetic merged view remains populated"
    );
    Ok(())
}

fn overlay(source: &Path, target: &Path) -> Result<()> {
    for entry in fs::read_dir(source)? {
        let entry = entry?;
        let from = entry.path();
        let to = target.join(entry.file_name());
        let kind = entry.file_type()?;
        if kind.is_dir() {
            fs::create_dir_all(&to)?;
            overlay(&from, &to)?;
        } else if kind.is_file() {
            if let Some(parent) = to.parent() {
                fs::create_dir_all(parent)?;
            }
            if to.try_exists()? {
                fs::remove_file(&to)?;
            }
            fs::copy(from, to)?;
        }
    }
    Ok(())
}
