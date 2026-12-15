//! Immutable headless generations. A selection pins a physical tree, not just a revision.
use crate::{
    config::{Config, HeadlessConfig},
    container::ContainerManager,
    db::Database,
    dirs::QumaDirs,
    headless::{exclusions::PolicyOperationGuard, provisioning::inventory},
    server_transition::TransitionGuard,
    spt::server::SptClient,
};
use anyhow::{ensure, Result};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use std::{
    collections::BTreeMap,
    fs::{self, File},
    io::{self, Write},
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    sync::Arc,
};

pub(crate) mod binding;
pub(crate) mod bootstrap;
pub(crate) mod gc;
pub(crate) mod generation;
pub(crate) mod mount;
pub(crate) mod private;
pub(crate) mod release;
pub(crate) mod retirement;
pub(crate) mod status;
pub(crate) mod switch;
pub(crate) mod worker;

pub(crate) type T = Arc<TransitionGuard>;
pub(crate) type P = Arc<PolicyOperationGuard>;

#[derive(Clone, Copy)]
pub(crate) struct Context<'a> {
    pub dirs: &'a QumaDirs,
    pub manager: &'a ContainerManager,
    pub db: &'a parking_lot::Mutex<Database>,
    pub spt: &'a SptClient,
    pub config: &'a Config,
}
impl<'a> Context<'a> {
    pub fn headless(self) -> Result<&'a HeadlessConfig> {
        ensure!(
            enabled(self.config) && !self.dirs.is_legacy(),
            "immutable generations require a separate nested installation"
        );
        self.config
            .headless
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("headless not configured"))
    }
    pub fn source(self) -> inventory::Source<'a> {
        inventory::Source {
            dirs: self.dirs,
            db: self.db,
            spt: self.spt,
            manager: self.manager,
            server_container: self.config.server_container.as_deref(),
            #[cfg(test)]
            observation_counter: None,
        }
    }
}
pub(crate) fn enabled(config: &Config) -> bool {
    config
        .headless
        .as_ref()
        .is_some_and(|h| h.immutable_generations)
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct Entry {
    pub path: PathBuf,
    pub role: String,
    pub sha256: String,
    pub size: u64,
    pub source: PathBuf,
    pub layer: usize,
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct Generation {
    pub id: String,
    pub key: String,
    pub lineage: String,
    pub revision: i64,
    pub certificate: String,
    pub files: Vec<Entry>,
    pub defaults: Vec<Entry>,
    pub launch_eligible: bool,
    pub eft_version: String,
    pub layout: String,
}
impl Generation {
    pub fn selection(&self) -> Selection {
        Selection {
            id: self.id.clone(),
            certificate: self.certificate.clone(),
            lineage: self.lineage.clone(),
            revision: self.revision,
        }
    }
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct Selection {
    pub id: String,
    pub certificate: String,
    pub lineage: String,
    pub revision: i64,
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct View {
    pub schema: u32,
    pub index: u32,
    pub instance: String,
    pub selected: Option<Selection>,
    pub pending: Option<Selection>,
    pub start_id: Option<String>,
    pub binding: Option<binding::Binding>,
    pub mount: Option<mount::Mount>,
    pub bootstrap: Option<bootstrap::Attempt>,
    pub baseline: BTreeMap<PathBuf, Option<String>>,
    pub private: serde_json::Value,
    pub roots: serde_json::Value,
}
impl View {
    pub fn new(index: u32) -> Self {
        Self {
            schema: 1,
            index,
            instance: token(),
            selected: None,
            pending: None,
            start_id: None,
            binding: None,
            mount: None,
            bootstrap: None,
            baseline: BTreeMap::new(),
            private: serde_json::Value::Null,
            roots: serde_json::Value::Null,
        }
    }
    fn validate(&self, index: u32) -> Result<()> {
        ensure!(
            self.schema == 1 && self.index == index && index > 0 && valid_token(&self.instance),
            "invalid client view receipt"
        );
        for s in self.selected.iter().chain(&self.pending) {
            ensure!(valid_token(&s.id), "invalid generation pin");
        }
        for path in self.baseline.keys() {
            relative(path)?;
        }
        Ok(())
    }
}
fn valid_token(id: &str) -> bool {
    id.len() == 32 && id.bytes().all(|x| x.is_ascii_hexdigit())
}
pub(crate) fn token() -> String {
    format!("{:032x}", rand::random::<u128>())
}
pub(crate) fn policy(d: &QumaDirs) -> PathBuf {
    d.root.join("headless-policy")
}
pub(crate) fn client_dir(d: &QumaDirs, n: u32) -> PathBuf {
    policy(d).join(format!("client-{n}"))
}
pub(crate) fn generations(d: &QumaDirs) -> PathBuf {
    d.overlays.join("headless/generations")
}
pub(crate) fn tree(d: &QumaDirs, id: &str) -> PathBuf {
    generations(d).join(id).join("tree")
}
pub(crate) fn upper(d: &QumaDirs, n: u32) -> PathBuf {
    d.headless_overlay(n).join("b1/upper")
}
pub(crate) fn work(d: &QumaDirs, n: u32) -> PathBuf {
    d.headless_overlay(n).join("b1/work")
}
pub(crate) fn source_path(d: &QumaDirs, entry: &Entry) -> Result<PathBuf> {
    relative(&entry.source)?;
    let root = match entry.layer {
        0 => d.runtime_upper(),
        1 => d.mod_overlay(),
        2 => d.spt_server.clone(),
        _ => anyhow::bail!("unknown source layer"),
    };
    Ok(root.join(&entry.source))
}
pub(crate) fn relative(p: &Path) -> Result<()> {
    let name = p
        .to_str()
        .ok_or_else(|| anyhow::anyhow!("non-UTF8 projected path"))?;
    ensure!(
        !name.contains('\\')
            && name
                .split('/')
                .all(|s| !matches!(s, "" | "." | "..") && !s.contains('\0')),
        "invalid relative path"
    );
    Ok(())
}
pub(crate) fn digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}
fn payload(path: &Path) -> Result<File> {
    let before = fs::symlink_metadata(path)?;
    ensure!(
        before.is_file() && before.nlink() == 1,
        "not a private regular file"
    );
    let file = File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let after = file.metadata()?;
    ensure!(
        after.is_file()
            && after.nlink() == 1
            && (before.dev(), before.ino()) == (after.dev(), after.ino()),
        "file changed during open"
    );
    Ok(file)
}
pub(crate) fn sha256(path: &Path) -> Result<String> {
    let mut hasher = Sha256::new();
    io::copy(&mut payload(path)?, &mut hasher)?;
    Ok(format!("{:x}", hasher.finalize()))
}
fn ensure_parent(dir: &Path) -> Result<()> {
    if dir.as_os_str().is_empty() {
        return Ok(());
    }
    if let Some(parent) = dir.parent() {
        ensure_parent(parent)?;
    }
    match fs::symlink_metadata(dir) {
        Ok(meta) => ensure!(meta.is_dir(), "aliased state directory"),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            match fs::DirBuilder::new().mode(0o700).create(dir) {
                Ok(()) => (),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => ensure!(
                    fs::symlink_metadata(dir)?.is_dir(),
                    "unexpected state directory"
                ),
                Err(e) => return Err(e.into()),
            }
            if let Some(parent) = dir.parent() {
                File::open(parent)?.sync_all()?;
            }
        }
        Err(e) => return Err(e.into()),
    }
    Ok(())
}
pub(crate) fn read_json<D: DeserializeOwned>(path: &Path) -> Result<Option<D>> {
    for parent in path
        .ancestors()
        .skip(1)
        .filter(|p| !p.as_os_str().is_empty())
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
    {
        match fs::symlink_metadata(parent) {
            Ok(m) => ensure!(m.is_dir(), "aliased state directory"),
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        }
    }
    match fs::symlink_metadata(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
        Ok(_) => Ok(Some(serde_json::from_reader(io::BufReader::new(payload(
            path,
        )?))?)),
    }
}
pub(crate) fn write_json<S: Serialize + ?Sized>(path: &Path, value: &S) -> Result<()> {
    let dir = path
        .parent()
        .ok_or_else(|| anyhow::anyhow!("no state directory"))?;
    ensure_parent(dir)?;
    match fs::symlink_metadata(path) {
        Ok(m) => ensure!(m.is_file() && m.nlink() == 1, "aliased state file"),
        Err(e) if e.kind() == io::ErrorKind::NotFound => (),
        Err(e) => return Err(e.into()),
    }
    let mut stage = tempfile::NamedTempFile::new_in(dir)?;
    {
        let mut writer = io::BufWriter::new(stage.as_file_mut());
        serde_json::to_writer(&mut writer, value)?;
        writer.flush()?;
    }
    stage.as_file().sync_all()?;
    stage.persist(path)?;
    File::open(dir)?.sync_all()?;
    Ok(())
}
pub(crate) fn read_view(d: &QumaDirs, n: u32) -> Result<Option<View>> {
    let view = read_json::<View>(&client_dir(d, n).join("view.json"))?;
    if let Some(v) = &view {
        v.validate(n)?;
    }
    Ok(view)
}
pub(crate) fn save_view(d: &QumaDirs, v: &View) -> Result<()> {
    v.validate(v.index)?;
    write_json(&client_dir(d, v.index).join("view.json"), v)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn reopening_keeps_both_pins_without_creating_missing_clients() {
        let temp = tempfile::tempdir().unwrap();
        let d = QumaDirs::from_root(temp.path().to_owned());
        assert!(read_view(&d, 1).unwrap().is_none());
        assert!(!policy(&d).exists());
        let mut v = View::new(1);
        let pin = || Selection {
            id: token(),
            certificate: "cert".into(),
            lineage: "local".into(),
            revision: 1,
        };
        v.selected = Some(pin());
        v.pending = Some(pin());
        save_view(&d, &v).unwrap();
        assert_eq!(read_view(&d, 1).unwrap(), Some(v.clone()));
        v.index = 2;
        write_json(&client_dir(&d, 1).join("view.json"), &v).unwrap();
        assert!(read_view(&d, 1).is_err());
    }
}
