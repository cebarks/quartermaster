//! Private, additive headless payload preparation. Receipts prove verification,
//! never grant deletion or overwrite authority over an unowned client file.
mod declarations;
pub(crate) mod inventory;

use crate::{
    dirs::QumaDirs,
    headless::exclusions::{PolicySnapshot, PreparationGuard},
    spt::{
        layered::LayeredFiles,
        scoped::{relative_path, ScopedDir},
        server::SptClient,
    },
};
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::File,
    io::{Read, Seek, SeekFrom, Write},
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
};
use xxhash_rust::xxh3::Xxh3;

#[cfg(test)]
use crate::spt::scoped::PAYLOAD_OPEN_ATTEMPTS;

#[cfg(test)]
thread_local! {
    static AFTER_NAMESPACE_VALIDATION: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
    static AFTER_PAYLOAD_OPEN: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
static BULK_READS: [std::sync::atomic::AtomicU64; 3] = [
    std::sync::atomic::AtomicU64::new(0),
    std::sync::atomic::AtomicU64::new(0),
    std::sync::atomic::AtomicU64::new(0),
];

/// Inventory calls, bytes hashed from publication, bytes copied from publication.
#[cfg(test)]
pub(crate) fn take_bulk_reads() -> [u64; 3] {
    std::array::from_fn(|index| BULK_READS[index].swap(0, std::sync::atomic::Ordering::Relaxed))
}

#[cfg(test)]
pub(crate) mod copy_probe {
    use std::sync::{mpsc, Mutex};
    use std::time::Duration;

    struct Probe {
        entered: mpsc::Sender<()>,
        release: mpsc::Receiver<()>,
        resumed: mpsc::Sender<bool>,
        fail: bool,
    }
    static PROBE: Mutex<Option<Probe>> = Mutex::new(None);

    pub(crate) fn arm(fail: bool) -> (mpsc::Receiver<()>, mpsc::Sender<()>) {
        let (entered, release, _) = arm_observed(fail);
        (entered, release)
    }

    pub(crate) fn arm_observed(
        fail: bool,
    ) -> (mpsc::Receiver<()>, mpsc::Sender<()>, mpsc::Receiver<bool>) {
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let (resumed_tx, resumed_rx) = mpsc::channel();
        assert!(
            PROBE
                .lock()
                .unwrap()
                .replace(Probe {
                    entered: entered_tx,
                    release: release_rx,
                    resumed: resumed_tx,
                    fail,
                })
                .is_none(),
            "copy probe already armed"
        );
        (entered_rx, release_tx, resumed_rx)
    }

    pub(super) fn after_write() -> anyhow::Result<()> {
        let probe = PROBE.lock().unwrap().take();
        if let Some(probe) = probe {
            probe
                .entered
                .send(())
                .map_err(|_| anyhow::anyhow!("copy observer gone"))?;
            let released = probe.release.recv_timeout(Duration::from_secs(10));
            // The old arm() discards this observation; its failure semantics stay unchanged.
            let _ = probe.resumed.send(released.is_ok());
            released?;
            if probe.fail {
                anyhow::bail!("injected mid-copy I/O failure");
            }
        }
        Ok(())
    }
}

#[cfg(test)]
pub(crate) mod inventory_probe {
    use std::sync::{mpsc, Mutex};
    use std::time::Duration;

    struct Probe {
        entered: mpsc::Sender<()>,
        release: mpsc::Receiver<()>,
        resumed: mpsc::Sender<bool>,
    }
    static PROBE: Mutex<Option<Probe>> = Mutex::new(None);

    pub(crate) fn arm() -> (mpsc::Receiver<()>, mpsc::Sender<()>) {
        let (entered, release, _) = arm_observed();
        (entered, release)
    }

    pub(crate) fn arm_observed() -> (mpsc::Receiver<()>, mpsc::Sender<()>, mpsc::Receiver<bool>) {
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let (resumed_tx, resumed_rx) = mpsc::channel();
        assert!(
            PROBE
                .lock()
                .unwrap()
                .replace(Probe {
                    entered: entered_tx,
                    release: release_rx,
                    resumed: resumed_tx,
                })
                .is_none(),
            "inventory probe already armed"
        );
        (entered_rx, release_tx, resumed_rx)
    }

    pub(super) fn after_open() -> anyhow::Result<()> {
        if let Some(probe) = PROBE.lock().unwrap().take() {
            probe
                .entered
                .send(())
                .map_err(|_| anyhow::anyhow!("inventory observer gone"))?;
            let released = probe.release.recv_timeout(Duration::from_secs(10));
            let _ = probe.resumed.send(released.is_ok());
            released?;
        }
        Ok(())
    }
}

/// Completion observes the worker body, not lease release. The fixture reaps
/// its runtime afterward to include destruction of the closure's captures.
#[cfg(test)]
pub(crate) mod worker_probe {
    use std::sync::{mpsc, Mutex};

    #[derive(Clone, Copy, PartialEq, Eq)]
    pub(crate) enum Phase {
        Inventory,
        Commit,
    }
    static SINK: Mutex<Option<(Phase, mpsc::Sender<()>)>> = Mutex::new(None);

    pub(crate) fn arm(phase: Phase) -> mpsc::Receiver<()> {
        let (tx, rx) = mpsc::channel();
        assert!(
            SINK.lock().unwrap().replace((phase, tx)).is_none(),
            "worker observer already armed"
        );
        rx
    }

    pub(crate) struct Completion(Option<mpsc::Sender<()>>);
    pub(crate) fn track(phase: Phase) -> Completion {
        let mut sink = SINK.lock().unwrap();
        Completion(
            if sink.as_ref().is_some_and(|(wanted, _)| *wanted == phase) {
                sink.take().map(|(_, tx)| tx)
            } else {
                None
            },
        )
    }
    impl Drop for Completion {
        fn drop(&mut self) {
            if let Some(tx) = self.0.take() {
                let _ = tx.send(());
            }
        }
    }
}

/// Observes the actual mutation worker after inventory capture, before any preparation write.
#[cfg(test)]
pub(crate) mod preparation_probe {
    use super::PreparationInventory;
    use std::{
        collections::BTreeMap,
        path::PathBuf,
        sync::{mpsc, Mutex},
        time::Duration,
    };

    #[derive(Debug)]
    pub(crate) struct Capture {
        pub files: BTreeMap<PathBuf, (String, u64)>,
    }
    struct Probe {
        entered: mpsc::Sender<Capture>,
        release: mpsc::Receiver<()>,
        resumed: mpsc::Sender<bool>,
    }
    static PROBE: Mutex<Option<Probe>> = Mutex::new(None);

    pub(crate) fn arm() -> (
        mpsc::Receiver<Capture>,
        mpsc::Sender<()>,
        mpsc::Receiver<bool>,
    ) {
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let (resumed_tx, resumed_rx) = mpsc::channel();
        assert!(
            PROBE
                .lock()
                .unwrap()
                .replace(Probe {
                    entered: entered_tx,
                    release: release_rx,
                    resumed: resumed_tx,
                })
                .is_none(),
            "preparation probe already armed"
        );
        (entered_rx, release_tx, resumed_rx)
    }

    pub(crate) fn before_apply(inventory: &PreparationInventory) -> anyhow::Result<()> {
        let probe = PROBE.lock().unwrap().take();
        if let Some(probe) = probe {
            let files = inventory
                .files
                .iter()
                .map(|(path, file)| (path.clone(), (file.digest.clone(), file.size)))
                .collect();
            probe
                .entered
                .send(Capture { files })
                .map_err(|_| anyhow::anyhow!("preparation observer gone"))?;
            let released = probe.release.recv_timeout(Duration::from_secs(10));
            let _ = probe.resumed.send(released.is_ok());
            released?;
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(test, derive(Serialize, Deserialize))]
pub enum VerificationMode {
    Cached,
    Full,
}

#[derive(Debug, Clone)]
pub(crate) struct PublishedFile {
    pub(crate) source: PathBuf,
    pub(crate) digest: String,
    pub(crate) size: u64,
    pub(crate) crc: Option<u32>,
}

#[derive(Debug, Clone)]
struct ManagedEvidence {
    hash: String,
    size: u64,
}

#[derive(Debug, Clone)]
struct InventoryDefinition {
    source: PathBuf,
    bundle: Option<(u64, u32)>,
    managed: Option<ManagedEvidence>,
}

#[derive(Debug, Clone)]
struct FileDigests {
    sha256: String,
    xxh3: String,
    size: u64,
    crc: u32,
}

#[derive(Debug, Clone)]
pub struct PreparationInventory {
    pub(crate) files: BTreeMap<PathBuf, PublishedFile>,
    pub(crate) identity: String,
}

#[derive(Debug, Default, Serialize)]
pub struct PreparationReport {
    pub completed: usize,
    pub pending: usize,
    pub conflicting: Vec<PathBuf>,
    pub source_bytes_read: u64,
    pub destination_bytes_read: u64,
    pub cached: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub publication: Option<PublicationDiagnosis>,
}

#[derive(Debug, Default, Serialize)]
pub struct PublicationDiagnosis {
    pub complete: bool,
    pub launch_eligible: bool,
    pub missing_keys: Vec<String>,
    pub unavailable: Vec<String>,
    pub boot_verified: bool,
    pub loaded_mods: usize,
    pub tracked_owners: usize,
    pub live_reads: usize,
    pub bundles: usize,
    pub defaults: usize,
    /// Candidate loadable paths before the eligibility filter.
    pub payloads: usize,
    pub included_payloads: usize,
    pub expected_absences: usize,
    pub verified_witnesses: usize,
}

impl From<&inventory::Observation> for PublicationDiagnosis {
    fn from(observation: &inventory::Observation) -> Self {
        Self {
            complete: observation.complete,
            launch_eligible: observation.launch_eligible,
            missing_keys: observation.missing_keys.clone(),
            unavailable: observation.unavailable.clone(),
            boot_verified: !observation.boot.id.is_empty()
                && !observation.boot.started_at.is_empty(),
            loaded_mods: observation.loaded.len(),
            tracked_owners: observation.facts.owners.len(),
            live_reads: observation.responses.len(),
            bundles: observation.declarations.len(),
            defaults: observation.defaults.len(),
            included_payloads: observation
                .inventory
                .files
                .keys()
                .filter(|path| {
                    matches!(
                        observation.roles.get(*path),
                        Some(
                            inventory::Role::Plugin
                                | inventory::Role::Patcher
                                | inventory::Role::Managed
                        )
                    )
                })
                .count(),
            payloads: observation
                .roles
                .values()
                .filter(|role| {
                    matches!(
                        role,
                        inventory::Role::Plugin
                            | inventory::Role::Patcher
                            | inventory::Role::Managed
                    )
                })
                .count(),
            expected_absences: observation
                .availability
                .values()
                .filter(|availability| {
                    matches!(
                        availability,
                        inventory::Availability::Exclude | inventory::Availability::Removed
                    )
                })
                .count(),
            verified_witnesses: observation.witnesses.len(),
        }
    }
}

impl PreparationReport {
    fn refuse_conflicts(&self) -> Result<()> {
        if !self.conflicting.is_empty() {
            bail!(
                "private client has {} conflicting published files: {:?}",
                self.conflicting.len(),
                self.conflicting
            );
        }
        Ok(())
    }
}

/// A failed owned-path prerequisite, carried without inspecting error wording.
#[derive(Debug)]
pub(crate) struct MaterializationConflict(pub(crate) PathBuf);

impl std::fmt::Display for MaterializationConflict {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "private materialization conflict: {}", self.0.display())
    }
}

/// Creation evidence, distinct from the disposable verification receipt.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct OwnedMaterialization {
    dev: u64,
    ino: u64,
    size: u64,
    sha256: String,
    token: String,
}

pub(crate) fn materializable(path: &Path) -> bool {
    path.starts_with("BepInEx/plugins") || path.starts_with("BepInEx/patchers")
}

impl OwnedMaterialization {
    pub(crate) fn valid(&self) -> bool {
        crate::headless::exclusions::valid_materialization_token(&self.token)
            && self.sha256.len() == 64
            && self
                .sha256
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    }

    pub(crate) fn verify(&self, upper: &ScopedDir, path: &Path) -> Result<()> {
        upper.require_unaliased_directories(path)?;
        let file = upper
            .read_overlay_file(path)?
            .context("owned materialization became a mask")?;
        let metadata = file.metadata()?;
        if metadata.nlink() != 1
            || metadata.uid() != unsafe { libc::geteuid() }
            || metadata.mode() & 0o022 != 0
            || metadata.dev() != self.dev
            || metadata.ino() != self.ino
            || crate::headless::exclusions::read_materialization_token(&file)?.as_ref()
                != Some(&self.token)
        {
            return Err(anyhow::anyhow!(
                "private materialization creation proof changed: {}",
                path.display()
            ))
            .with_context(|| MaterializationConflict(path.to_path_buf()));
        }
        Ok(())
    }

    /// Pending publication/cleanup requires the full payload, never sampled evidence.
    pub(crate) fn verify_full(&self, upper: &ScopedDir, path: &Path) -> Result<()> {
        self.verify(upper, path)?;
        let digests = digest_file(upper.read_file(path)?)?;
        if digests.sha256 != self.sha256 || digests.size != self.size {
            return Err(anyhow::anyhow!("private materialization content changed"))
                .with_context(|| MaterializationConflict(path.to_path_buf()));
        }
        self.verify(upper, path)
    }
}

#[cfg(test)]
pub(crate) mod success_observer {
    use super::{PreparationReport, VerificationMode};
    use serde::{Deserialize, Serialize};
    use std::{
        path::{Path, PathBuf},
        sync::Mutex,
    };

    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    pub(crate) struct Observation {
        pub root: PathBuf,
        pub client: u32,
        pub phase: String,
        pub mode: VerificationMode,
        pub guarded: bool,
        pub completed: usize,
        pub pending: usize,
        pub conflicting: Vec<PathBuf>,
        pub cached: usize,
        pub destination_bytes_read: u64,
        pub source_bytes_read: u64,
    }
    struct Sink {
        root: PathBuf,
        client: u32,
        phase: &'static str,
        reports: Vec<Observation>,
    }
    static SINK: Mutex<Option<Sink>> = Mutex::new(None);

    fn sink_path(root: &Path, client: u32, phase: &str) -> PathBuf {
        root.join(format!(
            ".quma-test-preparation-client-{client}-{phase}.json"
        ))
    }

    pub(crate) fn arm(root: &Path, client: u32, phase: &'static str) {
        let mut sink = SINK.lock().unwrap();
        assert!(sink.is_none(), "success observer already armed");
        assert!(
            !sink_path(root, client, phase).exists(),
            "prior observer artifact"
        );
        *sink = Some(Sink {
            root: root.to_owned(),
            client,
            phase,
            reports: Vec::new(),
        });
    }
    pub(crate) fn drain() -> Vec<Observation> {
        let sink = SINK.lock().unwrap().take().expect("observer not armed");
        let path = sink_path(&sink.root, sink.client, sink.phase);
        if path.exists() {
            std::fs::remove_file(path).unwrap();
        }
        sink.reports
    }
    pub(crate) fn disarm_after_panic() {
        if let Some(sink) = SINK.lock().unwrap().take() {
            let path = sink_path(&sink.root, sink.client, sink.phase);
            if path.exists() {
                std::fs::remove_file(path).unwrap();
            }
        }
    }
    pub(crate) fn read_owned(root: &Path, client: u32, phase: &str) -> Vec<Observation> {
        serde_json::from_slice(
            &std::fs::read(sink_path(root, client, phase))
                .expect("actual guarded report absent before Docker start"),
        )
        .unwrap()
    }
    pub(super) fn observe(
        root: &Path,
        client: u32,
        mode: VerificationMode,
        guarded: bool,
        report: &PreparationReport,
    ) {
        let mut sink = SINK.lock().unwrap();
        if let Some(sink) = sink.as_mut() {
            if sink.root == root && sink.client == client {
                sink.reports.push(Observation {
                    root: root.to_owned(),
                    client,
                    phase: sink.phase.to_owned(),
                    mode,
                    guarded,
                    completed: report.completed,
                    pending: report.pending,
                    conflicting: report.conflicting.clone(),
                    cached: report.cached,
                    destination_bytes_read: report.destination_bytes_read,
                    source_bytes_read: report.source_bytes_read,
                });
                std::fs::write(
                    sink_path(root, client, sink.phase),
                    serde_json::to_vec(&sink.reports).unwrap(),
                )
                .unwrap();
            }
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
struct Receipt {
    version: u32,
    upper_dev: u64,
    upper_ino: u64,
    inventory: String,
    files: BTreeMap<PathBuf, FileEvidence>,
}
#[derive(Debug, Serialize, Deserialize)]
struct FileEvidence {
    digest: String,
    #[serde(default)]
    sample: String,
    size: u64,
    dev: u64,
    ino: u64,
    mtime: i64,
    mtime_nsec: i64,
    #[serde(default)]
    ctime: i64,
    #[serde(default)]
    ctime_nsec: i64,
}

// Bound the unchanged-client content check to two small windows per file.
// Metadata alone is not evidence that a receipt still describes the bytes.
fn sample_file(file: &mut File, size: u64) -> Result<(String, u64)> {
    let mut hash = Sha256::new();
    let mut sampled = 0;
    let mut buf = [0u8; 4096];
    for offset in [0, size.saturating_sub(buf.len() as u64)] {
        file.seek(SeekFrom::Start(offset))?;
        let length = (size - offset).min(buf.len() as u64) as usize;
        file.read_exact(&mut buf[..length])?;
        hash.update(offset.to_le_bytes());
        hash.update(&buf[..length]);
        sampled += length as u64;
    }
    Ok((format!("{:x}", hash.finalize()), sampled))
}

fn digest_file(mut file: File) -> Result<FileDigests> {
    // try_clone shares the open-file description/offset with the evidence read.
    file.seek(SeekFrom::Start(0))?;
    let mut sha256 = Sha256::new();
    let mut xxh3 = Xxh3::new();
    let mut crc = !0u32;
    let mut size = 0u64;
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        size = size.checked_add(n as u64).context("file length overflow")?;
        sha256.update(&buf[..n]);
        xxh3.update(&buf[..n]);
        for &byte in &buf[..n] {
            crc ^= u32::from(byte);
            for _ in 0..8 {
                crc = (crc >> 1) ^ (0xEDB8_8320 & (0u32.wrapping_sub(crc & 1)));
            }
        }
    }
    Ok(FileDigests {
        sha256: format!("{:x}", sha256.finalize()),
        xxh3: format!("{:032x}", xxh3.digest128()),
        size,
        crc: !crc,
    })
}

fn canonical_xxh3_128(hash: &str) -> bool {
    hash.len() == 32
        && hash
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn managed_evidence(
    path: &Path,
    file: &crate::headless::exclusions::PolicyFile,
) -> Result<ManagedEvidence> {
    if file.legacy_pending {
        bail!(
            "tracked Managed dependency has pending recorded baseline: {}",
            path.display()
        );
    }
    let hash = file.hash.as_deref().with_context(|| {
        format!(
            "tracked Managed dependency missing recorded hash: {}",
            path.display()
        )
    })?;
    let size = file.size.with_context(|| {
        format!(
            "tracked Managed dependency missing recorded size: {}",
            path.display()
        )
    })?;
    if !canonical_xxh3_128(hash) {
        bail!(
            "tracked Managed dependency has malformed recorded hash: {}",
            path.display()
        );
    }
    let size = u64::try_from(size).with_context(|| {
        format!(
            "tracked Managed dependency has negative recorded size: {}",
            path.display()
        )
    })?;
    Ok(ManagedEvidence {
        hash: hash.to_owned(),
        size,
    })
}

fn exact_name(name: &str) -> Result<PathBuf> {
    let path = relative_path(name)?;
    let canonical = path.components().collect::<PathBuf>();
    if canonical.to_str() != Some(name) {
        bail!("noncanonical published path: {name:?}");
    }
    Ok(canonical)
}

fn bundle_paths(
    layout: crate::spt::layout::RuntimeLayout,
    entry: &crate::spt::server::BundleManifestEntry,
) -> Result<(PathBuf, PathBuf)> {
    let mod_path = exact_name(&entry.mod_path).with_context(|| {
        format!(
            "unsafe or inconsistent SPT bundle path: ModPath {:?}",
            entry.mod_path
        )
    })?;
    let filename = exact_name(&entry.file_name).with_context(|| {
        format!(
            "unsafe or inconsistent SPT bundle path: FileName {:?}",
            entry.file_name
        )
    })?;
    if mod_path.components().count() != 3 || !mod_path.starts_with("user/mods") {
        bail!(
            "unsafe or inconsistent SPT bundle path: ModPath {:?}",
            entry.mod_path
        );
    }
    let runtime = Path::new(layout.directory());
    let source = runtime.join(mod_path).join("bundles").join(&filename);
    let destination = runtime
        .join("user/cache/bundles")
        .join(format!("{:08X}", entry.crc))
        .join(filename);
    Ok((source, destination))
}

impl PreparationInventory {
    async fn from_client(
        dirs: &QumaDirs,
        spt: &SptClient,
        policy: &PolicySnapshot,
        guard: Option<PreparationGuard>,
    ) -> Result<Self> {
        let manifest = spt.bundle_manifest().await?;
        let dirs = dirs.clone();
        let policy = policy.clone();
        tokio::task::spawn_blocking(move || {
            #[cfg(test)]
            let _completed = worker_probe::track(worker_probe::Phase::Inventory);
            if let Some(held) = &guard {
                held.validate(&dirs, held.client())?;
            }
            let inventory = Self::from_manifest(&dirs, manifest, &policy);
            if let Some(held) = &guard {
                held.validate(&dirs, held.client())?;
            }
            inventory
        })
        .await?
    }

    fn from_manifest(
        dirs: &QumaDirs,
        manifest: Vec<crate::spt::server::BundleManifestEntry>,
        policy: &PolicySnapshot,
    ) -> Result<Self> {
        #[cfg(test)]
        BULK_READS[0].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let layers = LayeredFiles::open(dirs)?;
        #[cfg(test)]
        inventory_probe::after_open()?;
        let layout = crate::spt::layout::detect_layout(&dirs.spt_server)?;
        let mut definitions = BTreeMap::<PathBuf, InventoryDefinition>::new();
        let mut bundle_sources = BTreeSet::new();
        // Validate the complete typed inventory before opening or reducing a source.
        for entry in &manifest {
            let (source, destination) = bundle_paths(layout, entry)?;
            if definitions.contains_key(&destination) || !bundle_sources.insert(source.clone()) {
                bail!("duplicate or conflicting bundle inventory");
            }
            definitions.insert(
                destination,
                InventoryDefinition {
                    source,
                    bundle: Some((entry.size, entry.crc)),
                    managed: None,
                },
            );
        }
        let mut discovered = BTreeMap::new();
        for folder in ["BepInEx/plugins", "BepInEx/patchers", "BepInEx/config"] {
            for (path, evidence) in layers.visible_metadata_files(Path::new(folder))? {
                discovered.insert(path.clone(), evidence);
                if definitions
                    .insert(
                        path.clone(),
                        InventoryDefinition {
                            source: path,
                            bundle: None,
                            managed: None,
                        },
                    )
                    .is_some()
                {
                    bail!("duplicate client publication identity");
                }
            }
        }
        for (path, file) in policy.managed_dependencies() {
            if definitions
                .insert(
                    path.clone(),
                    InventoryDefinition {
                        source: path.clone(),
                        bundle: None,
                        managed: Some(managed_evidence(path, file)?),
                    },
                )
                .is_some()
            {
                bail!("duplicate Managed publication identity");
            }
        }
        for destination in definitions.keys() {
            for ancestor in destination.ancestors().skip(1) {
                if definitions.contains_key(ancestor) {
                    bail!("conflicting publication ancestor: {}", ancestor.display());
                }
            }
        }
        #[cfg(test)]
        AFTER_NAMESPACE_VALIDATION.with(|hook| {
            if let Some(hook) = hook.borrow_mut().take() {
                hook();
            }
        });
        layers.verify_identity()?;
        let mut confirmed = BTreeMap::new();
        for folder in ["BepInEx/plugins", "BepInEx/patchers", "BepInEx/config"] {
            confirmed.extend(layers.visible_metadata_files(Path::new(folder))?);
        }
        if confirmed != discovered {
            bail!("published namespace changed during inventory validation");
        }
        let mut files = BTreeMap::new();
        let mut identity = Sha256::new();
        for (destination, definition) in definitions {
            let InventoryDefinition {
                source,
                bundle,
                managed,
            } = definition;
            let (layer, file) = layers
                .read_exact_source(&source, discovered.contains_key(&source))?
                .with_context(|| format!("missing published source {}", source.display()))?;
            let opened_identity = crate::spt::scoped::PublicationIdentity::from_file(&file)?;
            if discovered
                .get(&source)
                .is_some_and(|expected| *expected != (layer, opened_identity.clone()))
            {
                bail!(
                    "published source changed after namespace validation: {}",
                    source.display()
                );
            }
            #[cfg(test)]
            AFTER_PAYLOAD_OPEN.with(|hook| {
                if let Some(hook) = hook.borrow_mut().take() {
                    hook();
                }
            });
            let digests = digest_file(file.try_clone()?)?;
            if crate::spt::scoped::PublicationIdentity::from_file(&file)? != opened_identity {
                bail!(
                    "published source changed during verification: {}",
                    source.display()
                );
            }
            #[cfg(test)]
            BULK_READS[1].fetch_add(digests.size, std::sync::atomic::Ordering::Relaxed);
            if let Some(expected) = managed {
                if digests.size != expected.size || digests.xxh3 != expected.hash {
                    bail!(
                        "tracked Managed source fails recorded hash/size verification: {}",
                        source.display()
                    );
                }
            }
            if let Some((expected_size, expected_crc)) = bundle {
                if digests.size != expected_size || digests.crc != expected_crc {
                    bail!("bundle CRC/size mismatch: {}", source.display());
                }
            }
            identity.update(destination.as_os_str().as_encoded_bytes());
            identity.update([0]);
            identity.update(source.as_os_str().as_encoded_bytes());
            identity.update([0]);
            identity.update(digests.sha256.as_bytes());
            identity.update(digests.size.to_le_bytes());
            files.insert(
                destination,
                PublishedFile {
                    source,
                    digest: digests.sha256,
                    size: digests.size,
                    crc: bundle.map(|b| b.1),
                },
            );
        }
        layers.verify_identity()?;
        Ok(Self {
            files,
            identity: format!("{:x}", identity.finalize()),
        })
    }
}

pub async fn load_inventory(
    dirs: &QumaDirs,
    spt: &SptClient,
    policy: &PolicySnapshot,
) -> Result<PreparationInventory> {
    load_inventory_inner(dirs, spt, policy, None).await
}

pub async fn load_inventory_for_preparation(
    dirs: &QumaDirs,
    spt: &SptClient,
    policy: &PolicySnapshot,
    guard: PreparationGuard,
) -> Result<PreparationInventory> {
    guard.validate(dirs, guard.client())?;
    load_inventory_inner(dirs, spt, policy, Some(guard)).await
}

async fn load_inventory_inner(
    dirs: &QumaDirs,
    spt: &SptClient,
    policy: &PolicySnapshot,
    guard: Option<PreparationGuard>,
) -> Result<PreparationInventory> {
    #[cfg(test)]
    if std::env::var_os("QUMA_TASK2_ROOT").is_some()
        && !["tick-running", "guard-copy", "guard-resume"].contains(
            &std::env::var("QUMA_TASK2_CASE")
                .unwrap_or_default()
                .as_str(),
        )
        && !std::env::var("QUMA_TASK2_CASE")
            .unwrap_or_default()
            .starts_with("diagnostic-")
        && !std::env::var("QUMA_TASK2_CASE")
            .unwrap_or_default()
            .starts_with("cold-publication-")
    {
        // Legacy Docker-bound lifecycle fixtures have no SPT endpoint. New
        // provisioning fixtures inject a real HTTP manifest via from_client.
        return Ok(PreparationInventory {
            files: BTreeMap::new(),
            identity: String::new(),
        });
    }
    match guard {
        Some(guard) => PreparationInventory::from_client(dirs, spt, policy, Some(guard)).await,
        None => load_inventory_from_client(dirs, spt, policy).await,
    }
}

pub(crate) async fn load_inventory_from_client(
    dirs: &QumaDirs,
    spt: &SptClient,
    policy: &PolicySnapshot,
) -> Result<PreparationInventory> {
    PreparationInventory::from_client(dirs, spt, policy, None).await
}

/// Creation always queries the live manifest, including in legacy test fixtures.
pub(crate) async fn load_inventory_from_client_for_preparation(
    dirs: &QumaDirs,
    spt: &SptClient,
    policy: &PolicySnapshot,
    guard: PreparationGuard,
) -> Result<PreparationInventory> {
    guard.validate(dirs, guard.client())?;
    PreparationInventory::from_client(dirs, spt, policy, Some(guard)).await
}

fn receipt_path(client: u32) -> PathBuf {
    PathBuf::from(format!("headless-policy/client-{client}/preparation.json"))
}
fn read_receipt(dirs: &QumaDirs, client: u32) -> Result<Option<Receipt>> {
    let root = ScopedDir::open(&dirs.root)?;
    match root.read_file(&receipt_path(client)) {
        Ok(file) => Ok(Some(
            serde_json::from_reader(file).context("invalid preparation receipt")?,
        )),
        Err(e)
            if e.downcast_ref::<std::io::Error>()
                .is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound) =>
        {
            Ok(None)
        }
        Err(e) => Err(e),
    }
}
fn evidence(file: &File, digest: &str) -> Result<(FileEvidence, u64)> {
    let m = file.metadata()?;
    let (sample, sampled) = sample_file(&mut file.try_clone()?, m.len())?;
    Ok((
        FileEvidence {
            digest: digest.to_string(),
            sample,
            size: m.len(),
            dev: m.dev(),
            ino: m.ino(),
            mtime: m.mtime(),
            mtime_nsec: m.mtime_nsec(),
            ctime: m.ctime(),
            ctime_nsec: m.ctime_nsec(),
        },
        sampled,
    ))
}
fn same_evidence(a: &FileEvidence, b: &FileEvidence) -> bool {
    a.digest == b.digest
        && a.sample == b.sample
        && a.size == b.size
        && a.dev == b.dev
        && a.ino == b.ino
        && a.mtime == b.mtime
        && a.mtime_nsec == b.mtime_nsec
        && a.ctime == b.ctime
        && a.ctime_nsec == b.ctime_nsec
}

/// A check never creates a lock, directory or receipt. Missing/conflicting
/// entries remain visible in the report, rather than being adopted as owned.
pub fn check_private_client(
    dirs: &QumaDirs,
    policy: &PolicySnapshot,
    client: u32,
    inventory: &PreparationInventory,
    mode: VerificationMode,
) -> Result<PreparationReport> {
    evaluate(dirs, policy, client, inventory, mode, None, false)
}

#[cfg(test)]
pub fn prepare_private_client(
    dirs: &QumaDirs,
    policy: &PolicySnapshot,
    client: u32,
    guard: &PreparationGuard,
    inventory: &PreparationInventory,
    mode: VerificationMode,
) -> Result<PreparationReport> {
    guard.validate(dirs, client)?;
    evaluate(dirs, policy, client, inventory, mode, Some(guard), false)
}

/// Commit genuine creations through the bounded journal batch before publishing
/// disposable verification receipts. Both stopped and created-client callers use
/// this same ordering while retaining their existing preparation capability.
pub(crate) fn prepare_for_reconciliation(
    dirs: &QumaDirs,
    policy: &PolicySnapshot,
    client: u32,
    guard: &PreparationGuard,
    inventory: &PreparationInventory,
    mode: VerificationMode,
) -> Result<PreparationReport> {
    guard.validate(dirs, client)?;
    evaluate(dirs, policy, client, inventory, mode, Some(guard), true)
}

pub(crate) fn confirm_source(layers: &LayeredFiles, published: &PublishedFile) -> Result<()> {
    let (_, file) = layers
        .read_exact_source(&published.source, false)?
        .context("published source disappeared during preparation")?;
    let observed = digest_file(file)?;
    if observed.sha256 != published.digest
        || observed.size != published.size
        || published.crc.is_some_and(|crc| observed.crc != crc)
    {
        bail!("published source mutated or failed verification");
    }
    layers.verify_identity()
}

/// One confined verified-copy implementation for owned stages and additive seeds.
/// Every temporary name is outside the admitted plugin/config/cache paths.
fn copy_verified_stage(
    upper: &ScopedDir,
    layers: &LayeredFiles,
    published: &PublishedFile,
    dirs: &QumaDirs,
    client: u32,
    guard: &PreparationGuard,
) -> Result<(PathBuf, File)> {
    guard.validate(dirs, client)?;
    let (_, mut source) = layers
        .read_exact_source(&published.source, false)?
        .context("published source disappeared during preparation")?;
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let (temporary, mut target) = loop {
        let next = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let path = PathBuf::from(format!(".quma-preparation-{}-{next}", std::process::id()));
        match upper.create_new_file(&path) {
            Ok(file) => break (path, file),
            Err(error)
                if error
                    .downcast_ref::<std::io::Error>()
                    .is_some_and(|error| error.kind() == std::io::ErrorKind::AlreadyExists) =>
            {
                continue
            }
            Err(error) => return Err(error),
        }
    };
    let copy = (|| -> Result<()> {
        let mut hash = Sha256::new();
        let mut crc = !0u32;
        let mut size = 0u64;
        let mut buf = [0u8; 64 * 1024];
        loop {
            let n = source.read(&mut buf)?;
            if n == 0 {
                break;
            }
            size = size.checked_add(n as u64).context("copy length overflow")?;
            hash.update(&buf[..n]);
            target.write_all(&buf[..n])?;
            #[cfg(test)]
            if size == 64 * 1024 {
                copy_probe::after_write()?;
            }
            for &byte in &buf[..n] {
                crc ^= u32::from(byte);
                for _ in 0..8 {
                    crc = (crc >> 1) ^ (0xEDB8_8320 & (0u32.wrapping_sub(crc & 1)));
                }
            }
        }
        #[cfg(test)]
        BULK_READS[2].fetch_add(size, std::sync::atomic::Ordering::Relaxed);
        if size != published.size
            || format!("{:x}", hash.finalize()) != published.digest
            || published.crc.is_some_and(|expected| !crc != expected)
        {
            bail!("published source mutated or failed verification");
        }
        target.sync_all()?;
        guard.validate(dirs, client)?;
        layers.verify_identity()
    })();
    if let Err(error) = copy {
        // Partial-copy cleanup is justified by the still-open exclusive creation
        // descriptor, never by its name or by a later matching digest.
        if let Ok(named) = upper.read_file(&temporary) {
            let created = target.metadata()?;
            let metadata = named.metadata()?;
            if created.dev() == metadata.dev()
                && created.ino() == metadata.ino()
                && metadata.nlink() == 1
            {
                let _ = upper.remove_file(&temporary);
            }
        }
        return Err(error);
    }
    Ok((temporary, target))
}

pub(crate) fn stage_owned_materialization(
    upper: &ScopedDir,
    layers: &LayeredFiles,
    published: &PublishedFile,
    dirs: &QumaDirs,
    client: u32,
    guard: &PreparationGuard,
) -> Result<(PathBuf, OwnedMaterialization)> {
    let (stage, created) = copy_verified_stage(upper, layers, published, dirs, client, guard)?;
    // This descriptor is the genuinely new staged object, not a reopened
    // existing DLL whose equal bytes might merely be verification evidence.
    let token = crate::headless::exclusions::create_materialization_token(&created)?;
    let metadata = created.metadata()?;
    let new = OwnedMaterialization {
        dev: metadata.dev(),
        ino: metadata.ino(),
        size: published.size,
        sha256: published.digest.clone(),
        token,
    };
    new.verify_full(upper, &stage)?;
    Ok((stage, new))
}

/// Verification never grants cleanup authority, but a previously verified unowned
/// DLL must not silently outlive its publication. This prerequisite only reads.
fn refuse_obsolete_verification_only_files(
    dirs: &QumaDirs,
    client: u32,
    receipt: Option<&Receipt>,
    inventory: &PreparationInventory,
    protected: &BTreeSet<PathBuf>,
    recovery_paths: &BTreeSet<PathBuf>,
) -> Result<()> {
    let Some(receipt) = receipt else {
        return Ok(());
    };
    let upper = ScopedDir::open(&dirs.headless_upper(client))?;
    let owners = crate::headless::exclusions::materialization_owners(dirs, client)?;
    for path in receipt.files.keys() {
        // Config seeds/cache stay additive; exclusions and pending destinations
        // remain the reconciler's responsibility, never the receipt's authority.
        if !materializable(path)
            || inventory.files.contains_key(path)
            || protected.contains(path)
            || recovery_paths.contains(path)
        {
            continue;
        }
        let existing = upper.entry_type(path).and_then(|kind| match kind {
            Some(kind) if kind.is_file() => {
                upper.require_unaliased_directories(path)?;
                upper.read_overlay_file(path)
            }
            _ => Ok(None),
        });
        let file = match existing {
            Ok(Some(file)) => file,
            Ok(None) => continue,
            Err(error)
                if error.downcast_ref::<std::io::Error>().is_some_and(|error| {
                    matches!(
                        error.kind(),
                        std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                    )
                }) =>
            {
                continue
            }
            Err(error) => return Err(error),
        };
        if let Some(owned) = owners.get(path) {
            owned
                .verify_full(&upper, path)
                .with_context(|| MaterializationConflict(path.clone()))?;
            continue;
        }
        // Neither an alias nor an attached token grants creation authority.
        drop(file);
        return Err(anyhow::anyhow!(
            "obsolete verification-only private file {} is no longer published; restore the publication or remove the private copy before starting",
            path.display()
        ))
        .with_context(|| MaterializationConflict(path.clone()));
    }
    Ok(())
}

fn evaluate(
    dirs: &QumaDirs,
    policy: &PolicySnapshot,
    client: u32,
    inventory: &PreparationInventory,
    mode: VerificationMode,
    guard: Option<&PreparationGuard>,
    capture_materializations: bool,
) -> Result<PreparationReport> {
    let mut report = PreparationReport::default();
    let (protected, recovery_paths) = if capture_materializations && guard.is_some() {
        crate::headless::exclusions::provisioning_recovery_preflight(
            dirs,
            policy,
            client,
            inventory.files.keys(),
        )
    } else {
        crate::headless::exclusions::provisioning_preflight(
            dirs,
            policy,
            client,
            inventory.files.keys(),
        )
        .map(|protected| (protected, BTreeSet::new()))
    }
    .or_else(|error| {
        if let Some(conflict) = error.downcast_ref::<MaterializationConflict>() {
            report.conflicting.push(conflict.0.clone());
            report.refuse_conflicts()?;
        }
        Err(error)
    })?;
    let upper_path = dirs.headless_upper(client);
    let upper = ScopedDir::open(&upper_path)?;
    let metadata = std::fs::metadata(&upper_path)?;
    let receipt = read_receipt(dirs, client)?;
    let trusted = receipt.as_ref().filter(|r| {
        r.version == 2
            && r.upper_dev == metadata.dev()
            && r.upper_ino == metadata.ino()
            && r.inventory == inventory.identity
    });
    // Removal changes inventory identity, so this must use the entire prior
    // receipt, not just the evidence admitted by the cached-verification filter.
    refuse_obsolete_verification_only_files(
        dirs,
        client,
        receipt.as_ref(),
        inventory,
        &protected,
        &recovery_paths,
    )?;
    let layers = LayeredFiles::open(dirs)?;
    let mut verified = BTreeMap::new();
    let mut pending = Vec::new();
    let mut replacements = BTreeMap::new();
    let mut recovery_sources = Vec::new();
    for (dest, published) in &inventory.files {
        if protected.contains(dest) {
            continue;
        }
        upper.require_unaliased_directories(dest)?;
        let existing = match upper.read_overlay_file(dest) {
            Ok(Some(file)) => Some(file),
            Ok(None) => bail!("private destination is masked: {}", dest.display()),
            Err(e)
                if e.downcast_ref::<std::io::Error>()
                    .is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound) =>
            {
                if upper.blocks_lower_layer(dest)? {
                    bail!(
                        "private destination has an unowned mask: {}",
                        dest.display()
                    );
                }
                None
            }
            Err(e) => return Err(e),
        };
        if let Some(file) = existing {
            let is_default = dest.starts_with("BepInEx/config/");
            let receipt_evidence = trusted.and_then(|r| r.files.get(dest));
            let (mut observed, sampled) = evidence(
                &file,
                receipt_evidence.map_or(published.digest.as_str(), |old| old.digest.as_str()),
            )?;
            report.destination_bytes_read += sampled;
            if receipt_evidence.is_some_and(|old| same_evidence(old, &observed))
                && mode == VerificationMode::Cached
            {
                report.cached += 1;
            } else {
                let digests = digest_file(file)?;
                report.destination_bytes_read += digests.size;
                if !is_default
                    && (digests.sha256 != published.digest || digests.size != published.size)
                {
                    if capture_materializations && materializable(dest) {
                        if let Some(old) =
                            crate::headless::exclusions::materialization_owner(dirs, client, dest)?
                        {
                            old.verify(&upper, dest)?;
                            // Identity/token survive an in-place operator edit.
                            // Only the full recorded content authorizes replacement.
                            if digests.sha256 == old.sha256 && digests.size == old.size {
                                replacements.insert(dest.clone(), old);
                                report.pending += 1;
                                pending.push((dest, published));
                                continue;
                            }
                        }
                    }
                    report.conflicting.push(dest.clone());
                    continue;
                }
                // A published config is a seed, not synchronization. Record
                // evidence of the existing operator bytes rather than claiming
                // they equal the published default.
                if is_default {
                    observed.digest = digests.sha256;
                }
            }
            if recovery_paths.contains(dest) {
                recovery_sources.push(published);
            }
            verified.insert(dest.clone(), observed);
            report.completed += 1;
            continue;
        }
        report.pending += 1;
        pending.push((dest, published));
    }
    if guard.is_some() {
        report.refuse_conflicts()?;
    }
    if let Some(guard) = guard {
        // The complete inventory/exclusion union has passed before the first
        // admitted payload or seed is published. Unchanged cached files above
        // are sampled once; batching does not add an unconditional full rehash.
        for (_, published) in &pending {
            confirm_source(&layers, published)?;
        }
        for published in recovery_sources {
            confirm_source(&layers, published)?;
        }
        if !recovery_paths.is_empty() {
            // Recovery may clean exact unused stages or advance ownership only
            // after all current destinations, sources and exclusions pass.
            crate::headless::exclusions::recover_materializations(dirs, policy, client, guard)?;
        }
        if capture_materializations {
            let plan: crate::headless::exclusions::MaterializationPlan =
                crate::headless::exclusions::plan_materializations(
                    dirs,
                    policy,
                    client,
                    inventory,
                    mode,
                    replacements,
                )?;
            crate::headless::exclusions::apply_materializations(dirs, client, plan, guard)?;
        }
        for (dest, published) in pending {
            guard.validate(dirs, client)?;
            let target = if capture_materializations && materializable(dest) {
                // Already committed by the bounded journal batch, not a second
                // copy and not authority reconstructed from a matching receipt.
                upper.read_file(dest)?
            } else {
                let (temporary, target) =
                    copy_verified_stage(&upper, &layers, published, dirs, client, guard)?;
                let parent = dest.parent().context("destination has no parent")?;
                upper.create_dir_all(parent)?;
                upper.require_unaliased_directories(dest)?;
                guard.validate(dirs, client)?;
                layers.verify_identity()?;
                upper.publish_new_file(&temporary, dest)?;
                target
            };
            upper.require_unaliased_directories(dest)?;
            let placed = upper.read_file(dest)?;
            let created = target.metadata()?;
            let named = placed.metadata()?;
            if created.dev() != named.dev() || created.ino() != named.ino() || named.nlink() != 1 {
                bail!("placed file no longer names our exclusive creation");
            }
            let digests = digest_file(placed.try_clone()?)?;
            report.destination_bytes_read += digests.size;
            if digests.sha256 != published.digest || digests.size != published.size {
                bail!("placed content failed verification");
            }
            report.source_bytes_read += published.size;
            let (observed, sampled) = evidence(&placed, &digests.sha256)?;
            report.destination_bytes_read += sampled;
            verified.insert(dest.clone(), observed);
            report.completed += 1;
            report.pending -= 1;
        }
        guard.validate(dirs, client)?;
        layers.verify_identity()?;
        let state = ScopedDir::open(&dirs.root)?;
        let receipt = Receipt {
            version: 2,
            upper_dev: metadata.dev(),
            upper_ino: metadata.ino(),
            inventory: inventory.identity.clone(),
            files: verified,
        };
        let path = receipt_path(client);
        let parent = path.parent().context("receipt has no parent")?;
        state.create_dir_all(parent)?;
        let tmp = parent.join("preparation.next");
        // A stale temporary receipt grants no authority; refuse nonregular entries.
        if state.read_file(&tmp).is_ok() {
            state.remove_file(&tmp)?;
        }
        let mut file = state.create_new_file(&tmp)?;
        serde_json::to_writer(&mut file, &receipt)?;
        file.sync_all()?;
        if let Err(error) = layers.verify_identity() {
            let _ = state.remove_file(&tmp);
            return Err(error);
        }
        state.replace_or_publish_file(&tmp, &path)?;
    }
    #[cfg(test)]
    success_observer::observe(&dirs.root, client, mode, guard.is_some(), &report);
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn preparation_guard(dirs: &QumaDirs) -> PreparationGuard {
        let transition = crate::server_transition::TransitionGuard::try_acquire(dirs).unwrap();
        let policy = crate::headless::exclusions::lifecycle::acquire(dirs, 1).unwrap();
        PreparationGuard::from_held(dirs, 1, transition, policy).unwrap()
    }
    use crate::db::Database;
    use crate::spt::server::BundleManifestEntry;

    fn inventory_from_manifest(
        dirs: &QumaDirs,
        manifest: Vec<BundleManifestEntry>,
    ) -> Result<PreparationInventory> {
        let policy = PolicySnapshot::load(&Database::open_in_memory()?)?;
        PreparationInventory::from_manifest(dirs, manifest, &policy)
    }

    #[test]
    fn bundle_paths_preserve_nested_names_and_runtime_layout() {
        use crate::spt::layout::RuntimeLayout;
        let mut entry = BundleManifestEntry {
            mod_path: "user/mods/BundleProbe".into(),
            file_name: "assets/example.bundle".into(),
            crc: 891568578,
            size: 3,
        };
        for (layout, runtime) in [
            (RuntimeLayout::Current, "SPT_Runtime"),
            (RuntimeLayout::Legacy, "SPT"),
        ] {
            let (source, destination) = bundle_paths(layout, &entry).unwrap();
            assert_eq!(
                source,
                PathBuf::from(format!(
                    "{runtime}/user/mods/BundleProbe/bundles/assets/example.bundle"
                ))
            );
            assert_eq!(
                destination,
                PathBuf::from(format!(
                    "{runtime}/user/cache/bundles/352441C2/assets/example.bundle"
                ))
            );
        }
        entry.crc = 0;
        entry.file_name = "example.bundle".into();
        assert!(bundle_paths(RuntimeLayout::Current, &entry)
            .unwrap()
            .1
            .ends_with("00000000/example.bundle"));
        entry.crc = u32::MAX;
        assert!(bundle_paths(RuntimeLayout::Current, &entry)
            .unwrap()
            .1
            .ends_with("FFFFFFFF/example.bundle"));
        for bad in [
            "",
            "/absolute",
            "C:/drive",
            "a\\b",
            "../bad",
            "a/../b",
            "a/./b",
            "a//b",
            "a/b/",
            "a\0b",
        ] {
            let mut malformed = entry.clone();
            malformed.file_name = bad.into();
            assert!(
                bundle_paths(RuntimeLayout::Current, &malformed).is_err(),
                "filename {bad:?}"
            );
        }
        for bad in [
            "",
            "/user/mods/x",
            "C:/mods/x",
            "user\\mods\\x",
            "user/mods/../x",
            "user/mods/./x",
            "user//mods/x",
            "user/mods/x/",
            "user/mods/x\0y",
            "other/mods/x",
            "SPT_Runtime/user/mods/x/bundles/a",
        ] {
            let mut malformed = entry.clone();
            malformed.mod_path = bad.into();
            assert!(
                bundle_paths(RuntimeLayout::Current, &malformed).is_err(),
                "mod path {bad:?}"
            );
        }
    }

    #[test]
    fn bundle_inventory_rejects_ancestor_paths_before_reads() {
        let temp = tempfile::tempdir().unwrap();
        let dirs = QumaDirs::from_root(temp.path().to_owned());
        std::fs::create_dir_all(&dirs.spt_server).unwrap();
        let plugin = dirs.spt_server.join("BepInEx/plugins/visible.dll");
        std::fs::create_dir_all(plugin.parent().unwrap()).unwrap();
        std::fs::write(plugin, b"visible publication").unwrap();
        let entry = |name: &str| BundleManifestEntry {
            mod_path: "user/mods/BundleProbe".into(),
            file_name: name.into(),
            crc: 891568578,
            size: 3,
        };
        for rows in [
            vec![entry("a.bundle"), entry("a.bundle/child.bundle")],
            vec![entry("a.bundle/child.bundle"), entry("a.bundle")],
        ] {
            PAYLOAD_OPEN_ATTEMPTS.with(|count| count.set(0));
            let err = inventory_from_manifest(&dirs, rows)
                .err()
                .expect("ancestor must fail");
            assert!(format!("{err:#}").contains("ancestor"), "{err:#}");
            assert_eq!(PAYLOAD_OPEN_ATTEMPTS.with(|count| count.get()), 0);
        }
        let mut bad_mod = entry("late.bundle");
        bad_mod.mod_path = "user/mods/../invalid".into();
        for rows in [
            vec![entry("valid.bundle"), entry("bad/../invalid.bundle")],
            vec![entry("valid.bundle"), bad_mod],
            vec![entry("valid.bundle"), entry("valid.bundle")],
        ] {
            PAYLOAD_OPEN_ATTEMPTS.with(|count| count.set(0));
            assert!(inventory_from_manifest(&dirs, rows).is_err());
            assert_eq!(PAYLOAD_OPEN_ATTEMPTS.with(|count| count.get()), 0);
        }
        PAYLOAD_OPEN_ATTEMPTS.with(|count| count.set(0));
        assert!(inventory_from_manifest(&dirs, vec![entry("missing.bundle")]).is_err());
        assert!(
            PAYLOAD_OPEN_ATTEMPTS.with(|count| count.get()) > 0,
            "oracle must observe attempted opens even if inventory fails"
        );
    }

    #[test]
    fn namespace_confirmation_refuses_insertions_replacements_and_layer_changes_before_reads() {
        for change in [
            "insert",
            "replace",
            "upper",
            "mutate",
            "same-size",
            "xattr",
            "missing-root",
        ] {
            let temp = tempfile::tempdir().unwrap();
            let dirs = QumaDirs::from_root(temp.path().to_owned());
            let plugin = dirs.spt_server.join("BepInEx/plugins/visible.dll");
            std::fs::create_dir_all(plugin.parent().unwrap()).unwrap();
            std::fs::write(&plugin, b"visible").unwrap();
            let upper = dirs.mod_overlay().join("BepInEx/plugins/visible.dll");
            if change == "upper" {
                std::fs::create_dir_all(dirs.mod_overlay()).unwrap();
            }
            let retained_original = dirs.root.join("retained-original.dll");
            let path = plugin.clone();
            let missing_root = dirs.runtime_upper();
            AFTER_NAMESPACE_VALIDATION.with(|hook| {
                *hook.borrow_mut() = Some(Box::new(move || {
                    match change {
                        "insert" => std::fs::write(path.with_file_name("new.dll"), b"new").unwrap(),
                        "replace" => {
                            std::fs::rename(&path, retained_original).unwrap();
                            std::fs::write(path, b"replacement").unwrap();
                        }
                        "upper" => {
                            std::fs::create_dir_all(upper.parent().unwrap()).unwrap();
                            std::fs::write(upper, b"upper").unwrap();
                        }
                        "mutate" => std::fs::write(path, b"changed size").unwrap(),
                        "same-size" => std::fs::write(path, b"changed").unwrap(),
                        "missing-root" => std::fs::create_dir_all(missing_root).unwrap(),
                        "xattr" => {
                            use std::os::fd::AsRawFd;
                            let file = std::fs::File::open(path).unwrap();
                            // SAFETY: live fixture file and constant attribute/value.
                            assert_eq!(
                                unsafe {
                                    libc::fsetxattr(
                                        file.as_raw_fd(),
                                        c"user.probe".as_ptr(),
                                        b"y".as_ptr().cast(),
                                        1,
                                        0,
                                    )
                                },
                                0
                            );
                        }
                        _ => unreachable!(),
                    }
                }))
            });
            PAYLOAD_OPEN_ATTEMPTS.with(|count| count.set(0));
            let error = inventory_from_manifest(&dirs, vec![])
                .expect_err(&format!("namespace mutation {change} must be refused"));
            let expected_stage = if change == "missing-root" {
                "installation layer appeared"
            } else {
                "published namespace changed during inventory validation"
            };
            assert!(
                format!("{error:#}").contains(expected_stage),
                "{change}: {error:#}"
            );
            assert_eq!(
                PAYLOAD_OPEN_ATTEMPTS.with(|count| count.get()),
                0,
                "{change}"
            );
        }
    }

    #[test]
    fn inventory_refuses_same_inode_change_after_readable_open() {
        let temp = tempfile::tempdir().unwrap();
        let dirs = QumaDirs::from_root(temp.path().to_owned());
        let plugin = dirs.spt_server.join("BepInEx/plugins/visible.dll");
        std::fs::create_dir_all(plugin.parent().unwrap()).unwrap();
        std::fs::write(&plugin, b"visible").unwrap();
        AFTER_PAYLOAD_OPEN.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move || {
                std::fs::write(plugin, b"changed").unwrap();
            }))
        });
        let error = inventory_from_manifest(&dirs, vec![]).unwrap_err();
        assert!(
            format!("{error:#}").contains("changed during verification"),
            "{error:#}"
        );
    }

    #[test]
    fn bundle_paths_accept_transport_fixture_or_explicit_capture() {
        use crate::spt::layout::RuntimeLayout;
        let body = match std::env::var_os("QUMA_BUNDLE_MANIFEST_CAPTURE") {
            Some(path) => std::fs::read(path).expect("read explicit captured manifest"),
            None => include_bytes!("../../tests/fixtures/spt/bundle-manifest-real-contract.json")
                .to_vec(),
        };
        let manifest: Vec<BundleManifestEntry> = serde_json::from_slice(&body).unwrap();
        assert!(!manifest.is_empty());
        for layout in [RuntimeLayout::Current, RuntimeLayout::Legacy] {
            let mut sources = BTreeSet::new();
            let mut destinations = BTreeSet::new();
            for entry in &manifest {
                let (source, destination) = bundle_paths(layout, entry).unwrap();
                assert!(sources.insert(source));
                assert!(destinations.insert(destination));
            }
            for path in &destinations {
                assert!(!path
                    .ancestors()
                    .skip(1)
                    .any(|parent| destinations.contains(parent)));
            }
        }
        println!(
            "validated {} manifest entries in both layouts",
            manifest.len()
        );
    }

    #[test]
    fn current_and_legacy_bundles_require_exact_bytes_before_private_placement() {
        for runtime in ["SPT_Runtime", "SPT"] {
            let temp = tempfile::tempdir().unwrap();
            let dirs = QumaDirs::from_root(temp.path().to_owned());
            let source = format!("{runtime}/user/mods/Native/bundles/assets/native.bundle");
            let published = dirs.mod_overlay().join(&source);
            std::fs::create_dir_all(published.parent().unwrap()).unwrap();
            std::fs::write(&published, b"bundle").unwrap();
            std::fs::create_dir_all(dirs.spt_server.join(runtime)).unwrap();
            for path in [
                dirs.headless_base.clone(),
                dirs.headless_upper(1),
                dirs.headless_work(1),
            ] {
                std::fs::create_dir_all(path).unwrap();
            }
            let entry = BundleManifestEntry {
                mod_path: "user/mods/Native".into(),
                file_name: "assets/native.bundle".into(),
                crc: 2776314621,
                size: 6,
            };
            let inventory = inventory_from_manifest(&dirs, vec![entry.clone()]).unwrap();
            let expected_identity = match runtime {
                "SPT_Runtime" => "80537d30eff7c300d4ee99e957f895d703c107ff93f42ecc33bcd69bebe578d2",
                "SPT" => "797f13339128426b6916d5be2a60f8666c98f01b432a28a6f493167ba30920fc",
                _ => unreachable!(),
            };
            assert_eq!(inventory.identity, expected_identity);
            let target = dirs.headless_upper(1).join(format!(
                "{runtime}/user/cache/bundles/A57B32FD/assets/native.bundle"
            ));
            assert!(inventory.files.contains_key(&PathBuf::from(format!(
                "{runtime}/user/cache/bundles/A57B32FD/assets/native.bundle"
            ))));
            std::fs::write(&published, b"changed").unwrap();
            assert!(inventory_from_manifest(&dirs, vec![entry.clone()]).is_err());
            let policy = PolicySnapshot::load(&Database::open_in_memory().unwrap()).unwrap();
            let guard = preparation_guard(&dirs);
            assert!(prepare_private_client(
                &dirs,
                &policy,
                1,
                &guard,
                &inventory,
                VerificationMode::Full
            )
            .is_err());
            assert!(!target.exists());
            assert!(!dirs
                .root
                .join("headless-policy/client-1/preparation.json")
                .exists());
            std::fs::write(&published, b"bundle").unwrap();
            assert_eq!(
                prepare_private_client(
                    &dirs,
                    &policy,
                    1,
                    &guard,
                    &inventory,
                    VerificationMode::Full,
                )
                .unwrap_or_else(|err| panic!("{runtime}: {err:#}"))
                .completed,
                1
            );
            assert_eq!(std::fs::read(target).unwrap(), b"bundle");
        }
    }

    #[test]
    fn destination_alias_refuses_and_unowned_configuration_survives() {
        use std::os::unix::fs::symlink;
        let temp = tempfile::tempdir().unwrap();
        let dirs = QumaDirs::from_root(temp.path().to_owned());
        let source = dirs.mod_overlay().join("BepInEx/config/native.cfg");
        std::fs::create_dir_all(source.parent().unwrap()).unwrap();
        std::fs::write(&source, b"published-default").unwrap();
        for path in [
            dirs.spt_server.clone(),
            dirs.headless_base.clone(),
            dirs.headless_upper(1),
            dirs.headless_work(1),
        ] {
            std::fs::create_dir_all(path).unwrap();
        }
        let inventory = inventory_from_manifest(&dirs, vec![]).unwrap();
        let policy = PolicySnapshot::load(&Database::open_in_memory().unwrap()).unwrap();
        let guard = preparation_guard(&dirs);
        let dest = dirs.headless_upper(1).join("BepInEx/config/native.cfg");
        std::fs::create_dir_all(dest.parent().unwrap()).unwrap();
        std::fs::write(&dest, b"player-settings").unwrap();
        let inode = std::fs::metadata(&dest).unwrap().ino();
        assert_eq!(
            prepare_private_client(
                &dirs,
                &policy,
                1,
                &guard,
                &inventory,
                VerificationMode::Full
            )
            .unwrap()
            .completed,
            1
        );
        assert_eq!(std::fs::read(&dest).unwrap(), b"player-settings");
        assert_eq!(std::fs::metadata(&dest).unwrap().ino(), inode);
        let receipt_path = dirs.root.join("headless-policy/client-1/preparation.json");
        let receipt_before = std::fs::read(&receipt_path).unwrap();
        let receipt: serde_json::Value = serde_json::from_slice(&receipt_before).unwrap();
        assert_eq!(
            receipt["files"]["BepInEx/config/native.cfg"]["digest"],
            format!("{:x}", Sha256::digest(b"player-settings"))
        );
        std::fs::remove_file(&dest).unwrap();
        let sentinel = dirs.headless_upper(1).join("player.cfg");
        std::fs::write(&sentinel, b"sentinel").unwrap();
        symlink(&sentinel, &dest).unwrap();
        assert!(prepare_private_client(
            &dirs,
            &policy,
            1,
            &guard,
            &inventory,
            VerificationMode::Full
        )
        .is_err());
        assert_eq!(std::fs::read(&sentinel).unwrap(), b"sentinel");
        assert_eq!(std::fs::read(receipt_path).unwrap(), receipt_before);
    }

    #[test]
    fn publication_honors_layer_precedence_whiteouts_and_opaque_parents() {
        let temp = tempfile::tempdir().unwrap();
        let dirs = QumaDirs::from_root(temp.path().to_owned());
        let rel = Path::new("BepInEx/plugins/Layer.dll");
        for (root, bytes) in [
            (dirs.spt_server.clone(), b"base".as_slice()),
            (dirs.mod_overlay(), b"mod".as_slice()),
            (dirs.runtime_upper(), b"runtime".as_slice()),
        ] {
            let file = root.join(rel);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, bytes).unwrap();
        }
        let identity = |dirs: &QumaDirs| {
            inventory_from_manifest(dirs, vec![])
                .unwrap()
                .files
                .get(rel)
                .unwrap()
                .digest
                .clone()
        };
        assert_eq!(identity(&dirs), format!("{:x}", Sha256::digest(b"runtime")));
        let upper = dirs.runtime_upper().join(rel);
        std::fs::remove_file(&upper).unwrap();
        assert_eq!(identity(&dirs), format!("{:x}", Sha256::digest(b"mod")));
        std::fs::write(upper.with_file_name(".wh.Layer.dll"), b"").unwrap();
        let hidden = inventory_from_manifest(&dirs, vec![]).unwrap();
        assert!(!hidden.files.contains_key(rel));
        std::fs::remove_file(upper.with_file_name(".wh.Layer.dll")).unwrap();
        std::fs::write(upper.with_file_name(".wh..wh..opq"), b"").unwrap();
        let opaque = inventory_from_manifest(&dirs, vec![]).unwrap();
        assert!(!opaque.files.contains_key(rel));
    }

    #[test]
    fn unsafe_published_entries_and_replaced_source_root_refuse() {
        use std::os::unix::fs::symlink;
        let temp = tempfile::tempdir().unwrap();
        let dirs = QumaDirs::from_root(temp.path().to_owned());
        let folder = dirs.mod_overlay().join("BepInEx/plugins");
        std::fs::create_dir_all(&folder).unwrap();
        let target = folder.join("Safe.dll");
        std::fs::write(&target, b"safe").unwrap();
        let good = inventory_from_manifest(&dirs, vec![]).unwrap();
        assert_eq!(good.files.len(), 1);
        symlink(&target, folder.join("Alias.dll")).unwrap();
        assert!(inventory_from_manifest(&dirs, vec![]).is_err());
        std::fs::remove_file(folder.join("Alias.dll")).unwrap();
        let fifo = folder.join("Special.dll");
        use std::os::unix::ffi::OsStrExt;
        let path = std::ffi::CString::new(fifo.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
        assert!(inventory_from_manifest(&dirs, vec![]).is_err());
        std::fs::remove_file(fifo).unwrap();

        let layers = LayeredFiles::open(&dirs).unwrap();
        let moved = dirs.root.join("old-publication");
        std::fs::rename(dirs.mod_overlay(), &moved).unwrap();
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(&target, b"replacement").unwrap();
        assert!(layers
            .read_exact_source(Path::new("BepInEx/plugins/Safe.dll"), true)
            .is_err());
        assert_eq!(
            std::fs::read(moved.join("BepInEx/plugins/Safe.dll")).unwrap(),
            b"safe"
        );
        assert_eq!(std::fs::read(&target).unwrap(), b"replacement");
    }

    #[test]
    fn pending_managed_baseline_is_refused_with_matching_canonical_evidence() {
        let temp = tempfile::tempdir().unwrap();
        let dirs = QumaDirs::from_root(temp.path().to_owned());
        for path in [
            dirs.headless_base.clone(),
            dirs.headless_upper(1),
            dirs.headless_work(1),
            dirs.mod_overlay(),
        ] {
            std::fs::create_dir_all(path).unwrap();
        }
        let name = "EscapeFromTarkov_Data/Managed/Dependency.dll";
        let bytes = b"unchanged managed dependency";
        let hash = format!("{:032x}", xxhash_rust::xxh3::xxh3_128(bytes));
        let source = dirs.mod_overlay().join(name);
        std::fs::create_dir_all(source.parent().unwrap()).unwrap();
        std::fs::write(&source, bytes).unwrap();
        let db = Database::open_in_memory().unwrap();
        let first_mod = db
            .insert_mod(None, None, "Dependency", None, "1", "local", None, None)
            .unwrap();
        let first_file = db
            .insert_file(first_mod, name, Some(&hash), Some(bytes.len() as i64))
            .unwrap();
        let inventory =
            PreparationInventory::from_manifest(&dirs, vec![], &PolicySnapshot::load(&db).unwrap())
                .unwrap();
        assert!(inventory.files.contains_key(Path::new(name)));
        db.conn()
            .execute(
                "INSERT INTO pending_file_rehashes (file_id) VALUES (?1)",
                [first_file],
            )
            .unwrap();
        let tracked = db.get_all_tracked_files().unwrap();
        assert_eq!(tracked.len(), 1);
        assert_eq!(tracked[0].id, first_file);
        assert!(tracked[0].legacy_pending);
        let error =
            PreparationInventory::from_manifest(&dirs, vec![], &PolicySnapshot::load(&db).unwrap())
                .expect_err(
                    "pending Managed baseline must refuse despite matching canonical evidence",
                );
        let diagnostic = format!("{error:#}");
        assert!(
            diagnostic.contains("pending") && diagnostic.contains(name),
            "{diagnostic}"
        );

        let second_mod = db
            .insert_mod(
                None,
                None,
                "Duplicate dependency",
                None,
                "1",
                "local",
                None,
                None,
            )
            .unwrap();
        let second_file = db
            .insert_file(
                second_mod,
                "EscapeFromTarkov_Data/Managed/./Dependency.dll",
                Some(&hash),
                Some(bytes.len() as i64),
            )
            .unwrap();
        for pending_file in [first_file, second_file] {
            db.conn()
                .execute("DELETE FROM pending_file_rehashes", [])
                .unwrap();
            db.conn()
                .execute(
                    "INSERT INTO pending_file_rehashes (file_id) VALUES (?1)",
                    [pending_file],
                )
                .unwrap();
            let tracked = db.get_all_tracked_files().unwrap();
            assert_eq!(tracked.len(), 2);
            assert_eq!(
                tracked
                    .iter()
                    .map(|file| file.id)
                    .collect::<std::collections::BTreeSet<_>>(),
                std::collections::BTreeSet::from([first_file, second_file]),
            );
            for file in &tracked {
                assert_eq!(file.legacy_pending, file.id == pending_file);
            }
            let error = PreparationInventory::from_manifest(
                &dirs,
                vec![],
                &PolicySnapshot::load(&db).unwrap(),
            )
            .expect_err(
                "an identical fresh owner must not erase pending provenance in either order",
            );
            let diagnostic = format!("{error:#}");
            assert!(
                diagnostic.contains("pending") && diagnostic.contains(name),
                "{diagnostic}"
            );
        }
        db.save_groups_atomic(&[(
            "No Headless".into(),
            "no-headless".into(),
            "optional".into(),
            true,
            vec![first_mod, second_mod],
        )])
        .unwrap();
        let inventory =
            PreparationInventory::from_manifest(&dirs, vec![], &PolicySnapshot::load(&db).unwrap())
                .expect("excluded pending owners must not block inventory");
        assert!(!inventory.files.contains_key(Path::new(name)));
        db.save_groups_atomic(&[]).unwrap();
        db.conn()
            .execute("DELETE FROM pending_file_rehashes", [])
            .unwrap();
        assert!(db
            .get_all_tracked_files()
            .unwrap()
            .iter()
            .all(|file| !file.legacy_pending));
        let inventory =
            PreparationInventory::from_manifest(&dirs, vec![], &PolicySnapshot::load(&db).unwrap())
                .expect("explicit marker removal restores otherwise valid Managed evidence");
        assert!(inventory.files.contains_key(Path::new(name)));
        assert_eq!(std::fs::read(source).unwrap(), bytes);
    }

    #[test]
    fn tracked_managed_dependency_requires_stable_source_and_preserves_private_sentinels() {
        let name = "EscapeFromTarkov_Data/Managed/Dependency.dll";
        let original = b"original";
        let valid_hash = format!("{:032x}", xxhash_rust::xxh3::xxh3_128(original));
        let legacy_hash = format!("{:x}", Sha256::digest(original));

        let policy = |hash: Option<&str>, size: Option<i64>| {
            let db = Database::open_in_memory().unwrap();
            let id = db
                .insert_mod(None, None, "Dependency", None, "1", "local", None, None)
                .unwrap();
            db.insert_file(id, name, hash, size).unwrap();
            PolicySnapshot::load(&db).unwrap()
        };
        let dirs = || {
            let temp = tempfile::tempdir().unwrap();
            let dirs = QumaDirs::from_root(temp.path().to_owned());
            for path in [
                dirs.headless_base.clone(),
                dirs.headless_upper(1),
                dirs.headless_work(1),
                dirs.mod_overlay(),
            ] {
                std::fs::create_dir_all(path).unwrap();
            }
            (temp, dirs)
        };
        let assert_inventory_error = |label: &str,
                                      hash: Option<&str>,
                                      size: Option<i64>,
                                      bytes: Option<&[u8]>,
                                      fragment: &str| {
            let (_temp, dirs) = dirs();
            let source = dirs.mod_overlay().join(name);
            std::fs::create_dir_all(source.parent().unwrap()).unwrap();
            if let Some(bytes) = bytes {
                std::fs::write(&source, bytes).unwrap();
            }
            let error = PreparationInventory::from_manifest(&dirs, vec![], &policy(hash, size))
                .unwrap_err();
            let actual = format!("{error:#}");
            assert!(actual.contains(fragment), "{label}: {actual}");
        };

        assert_inventory_error(
            "missing source",
            Some(&valid_hash),
            Some(original.len() as i64),
            None,
            "missing published source",
        );
        assert_inventory_error(
            "missing hash",
            None,
            Some(original.len() as i64),
            Some(original),
            "missing recorded hash",
        );
        assert_inventory_error(
            "missing size",
            Some(&valid_hash),
            None,
            Some(original),
            "missing recorded size",
        );
        assert_inventory_error(
            "negative size",
            Some(&valid_hash),
            Some(-1),
            Some(original),
            "negative recorded size",
        );
        assert_inventory_error(
            "legacy hash",
            Some(&legacy_hash),
            Some(original.len() as i64),
            Some(original),
            "malformed recorded hash",
        );
        assert_inventory_error(
            "size mismatch before load",
            Some(&valid_hash),
            Some((original.len() - 1) as i64),
            Some(original),
            "fails recorded hash/size verification",
        );
        assert_inventory_error(
            "mutation before load",
            Some(&valid_hash),
            Some(original.len() as i64),
            Some(b"mutated!"),
            "fails recorded hash/size verification",
        );

        let (_temp, dirs) = dirs();
        let source = dirs.mod_overlay().join(name);
        std::fs::create_dir_all(source.parent().unwrap()).unwrap();
        let sentinel = dirs.headless_upper(1).join("user/profiles/sentinel");
        std::fs::create_dir_all(sentinel.parent().unwrap()).unwrap();
        std::fs::write(&sentinel, b"profile unchanged").unwrap();
        std::fs::write(&source, original).unwrap();
        let policy = policy(Some(&valid_hash), Some(original.len() as i64));
        let inventory = PreparationInventory::from_manifest(&dirs, vec![], &policy).unwrap();
        assert!(inventory.files.contains_key(Path::new(name)));
        std::fs::write(&source, b"mutation-after").unwrap();
        let guard = preparation_guard(&dirs);
        let error = prepare_private_client(
            &dirs,
            &policy,
            1,
            &guard,
            &inventory,
            VerificationMode::Full,
        )
        .unwrap_err();
        assert!(format!("{error:#}").contains("published source mutated or failed verification"));
        assert!(!dirs.headless_upper(1).join(name).exists());
        assert_eq!(std::fs::read(sentinel).unwrap(), b"profile unchanged");
    }

    #[test]
    fn diagnostic_is_read_only_and_cached_content_check_is_bounded() {
        let temp = tempfile::tempdir().unwrap();
        let dirs = QumaDirs::from_root(temp.path().to_owned());
        for path in [
            dirs.headless_base.clone(),
            dirs.headless_upper(1),
            dirs.headless_work(1),
            dirs.mod_overlay(),
        ] {
            std::fs::create_dir_all(path).unwrap();
        }
        let published = dirs.mod_overlay().join("BepInEx/plugins/Sample.dll");
        std::fs::create_dir_all(published.parent().unwrap()).unwrap();
        let bytes = vec![b'x'; 16 * 1024];
        std::fs::write(&published, &bytes).unwrap();
        let policy = PolicySnapshot::load(&Database::open_in_memory().unwrap()).unwrap();
        let inventory = inventory_from_manifest(&dirs, vec![]).unwrap();
        let state = dirs.root.join("headless-policy/client-1");
        let initial =
            check_private_client(&dirs, &policy, 1, &inventory, VerificationMode::Cached).unwrap();
        assert_eq!((initial.pending, initial.completed), (1, 0));
        assert!(
            !state.exists(),
            "diagnostic must not create a lock, journal or receipt"
        );
        let guard = preparation_guard(&dirs);
        let first = prepare_private_client(
            &dirs,
            &policy,
            1,
            &guard,
            &inventory,
            VerificationMode::Full,
        )
        .unwrap();
        assert_eq!((first.pending, first.completed), (0, 1));
        let dest = dirs.headless_upper(1).join("BepInEx/plugins/Sample.dll");
        assert_eq!(std::fs::read(&dest).unwrap(), bytes);
        assert!(state.join("preparation.json").is_file());
        let cached =
            check_private_client(&dirs, &policy, 1, &inventory, VerificationMode::Cached).unwrap();
        assert_eq!((cached.completed, cached.cached, cached.pending), (1, 1, 0));
        assert_eq!(cached.destination_bytes_read, 8192);
        let full =
            check_private_client(&dirs, &policy, 1, &inventory, VerificationMode::Full).unwrap();
        assert_eq!(full.cached, 0);
        assert_eq!(full.destination_bytes_read, bytes.len() as u64 + 8192);

        let old_mtime = std::fs::metadata(&dest).unwrap().modified().unwrap();
        let mut file = std::fs::OpenOptions::new().write(true).open(&dest).unwrap();
        file.write_all(b"bad!").unwrap();
        file.set_times(std::fs::FileTimes::new().set_modified(old_mtime))
            .unwrap();
        drop(file);
        assert_eq!(
            std::fs::metadata(&dest).unwrap().modified().unwrap(),
            old_mtime
        );
        let checked =
            check_private_client(&dirs, &policy, 1, &inventory, VerificationMode::Cached).unwrap();
        assert_eq!(checked.cached, 0);
        assert_eq!(
            checked.conflicting,
            vec![PathBuf::from("BepInEx/plugins/Sample.dll")]
        );
        assert!(prepare_private_client(
            &dirs,
            &policy,
            1,
            &guard,
            &inventory,
            VerificationMode::Cached
        )
        .is_err());
        assert_eq!(&std::fs::read(&dest).unwrap()[..4], b"bad!");

        std::fs::write(&dest, &bytes).unwrap();
        let receipt = state.join("preparation.json");
        let mut forged: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&receipt).unwrap()).unwrap();
        forged["version"] = 1.into();
        std::fs::write(&receipt, serde_json::to_vec(&forged).unwrap()).unwrap();
        let stale =
            check_private_client(&dirs, &policy, 1, &inventory, VerificationMode::Cached).unwrap();
        assert_eq!(
            stale.cached, 0,
            "old or forged receipt requires real verification"
        );
        assert!(stale.destination_bytes_read >= bytes.len() as u64);
    }

    #[test]
    fn failed_completion_reopens_and_reuses_complete_file_without_adopting_edits() {
        if let Some(root) = std::env::var_os("QUMA_TEST_PREPARATION_REOPEN") {
            let dirs = QumaDirs::from_root(PathBuf::from(root));
            let policy = PolicySnapshot::load(&Database::open_in_memory().unwrap()).unwrap();
            let inventory = inventory_from_manifest(&dirs, vec![]).unwrap();
            let guard = preparation_guard(&dirs);
            let resumed = prepare_private_client(
                &dirs,
                &policy,
                1,
                &guard,
                &inventory,
                VerificationMode::Cached,
            )
            .unwrap();
            assert_eq!(
                (
                    resumed.completed,
                    resumed.pending,
                    resumed.source_bytes_read
                ),
                (1, 0, 0)
            );
            return;
        }
        let temp = tempfile::tempdir().unwrap();
        let dirs = QumaDirs::from_root(temp.path().to_owned());
        for path in [
            dirs.headless_base.clone(),
            dirs.headless_upper(1),
            dirs.headless_work(1),
            dirs.mod_overlay(),
        ] {
            std::fs::create_dir_all(path).unwrap();
        }
        let rel = Path::new("BepInEx/plugins/Example.dll");
        let source = dirs.mod_overlay().join(rel);
        std::fs::create_dir_all(source.parent().unwrap()).unwrap();
        std::fs::write(&source, b"published").unwrap();
        let unrelated = dirs.headless_upper(1).join("unrelated.txt");
        std::fs::write(&unrelated, b"keep").unwrap();
        let policy = PolicySnapshot::load(&Database::open_in_memory().unwrap()).unwrap();
        let inventory = inventory_from_manifest(&dirs, vec![]).unwrap();
        let guard = preparation_guard(&dirs);
        let state = dirs.root.join("headless-policy/client-1");
        std::fs::create_dir_all(&state).unwrap();
        std::fs::create_dir(state.join("preparation.next")).unwrap();
        assert!(prepare_private_client(
            &dirs,
            &policy,
            1,
            &guard,
            &inventory,
            VerificationMode::Cached
        )
        .is_err());
        let placed = dirs.headless_upper(1).join(rel);
        assert_eq!(std::fs::read(&placed).unwrap(), b"published");
        assert!(!state.join("preparation.json").exists());
        assert_eq!(std::fs::read(&unrelated).unwrap(), b"keep");
        let placed_inode = std::fs::metadata(&placed).unwrap().ino();
        drop(guard);
        std::fs::remove_dir(state.join("preparation.next")).unwrap();
        let child = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "headless::provisioning::tests::failed_completion_reopens_and_reuses_complete_file_without_adopting_edits"])
            .env("QUMA_TEST_PREPARATION_REOPEN", &dirs.root)
            .output().unwrap();
        assert!(
            child.status.success(),
            "reopened process: {}",
            String::from_utf8_lossy(&child.stderr)
        );
        assert_eq!(std::fs::metadata(&placed).unwrap().ino(), placed_inode);
        assert!(state.join("preparation.json").is_file());
        let guard = preparation_guard(&dirs);

        std::fs::write(&source, b"new-published").unwrap();
        let changed = inventory_from_manifest(&dirs, vec![]).unwrap();
        assert!(prepare_private_client(
            &dirs,
            &policy,
            1,
            &guard,
            &changed,
            VerificationMode::Cached
        )
        .is_err());
        assert_eq!(std::fs::read(&placed).unwrap(), b"published");
        assert_eq!(std::fs::read(&unrelated).unwrap(), b"keep");
    }

    #[test]
    fn manifest_rejects_incomplete_unsafe_and_conflicting_entries_before_preparation() {
        for runtime in ["SPT_Runtime", "SPT"] {
            let temp = tempfile::tempdir().unwrap();
            let dirs = QumaDirs::from_root(temp.path().to_owned());
            let source = format!("{runtime}/user/mods/Example/bundles/example.bundle");
            let published = dirs.mod_overlay().join(&source);
            std::fs::create_dir_all(published.parent().unwrap()).unwrap();
            std::fs::write(&published, b"bundle").unwrap();
            std::fs::create_dir_all(dirs.spt_server.join(runtime)).unwrap();
            let valid = BundleManifestEntry {
                mod_path: "user/mods/Example".into(),
                file_name: "example.bundle".into(),
                crc: 2776314621,
                size: 6,
            };
            let inventory = inventory_from_manifest(&dirs, vec![valid.clone()]).unwrap();
            assert!(inventory.files.contains_key(&PathBuf::from(format!(
                "{runtime}/user/cache/bundles/A57B32FD/example.bundle"
            ))));
            assert!(inventory_from_manifest(&dirs, vec![valid.clone(), valid.clone()]).is_err());
            let second = format!("{runtime}/user/mods/Other/bundles/example.bundle");
            let second_path = dirs.mod_overlay().join(&second);
            std::fs::create_dir_all(second_path.parent().unwrap()).unwrap();
            std::fs::write(&second_path, b"bundle").unwrap();
            assert!(
                inventory_from_manifest(
                    &dirs,
                    vec![
                        valid.clone(),
                        BundleManifestEntry {
                            mod_path: "user/mods/Other".into(),
                            ..valid.clone()
                        }
                    ]
                )
                .is_err(),
                "distinct sources cannot collide on one effective cache identity"
            );
            assert!(
                inventory_from_manifest(
                    &dirs,
                    vec![
                        valid.clone(),
                        BundleManifestEntry {
                            crc: 0,
                            ..valid.clone()
                        }
                    ]
                )
                .is_err(),
                "one source cannot carry conflicting cache identities"
            );
            for bad in [
                BundleManifestEntry {
                    size: 5,
                    ..valid.clone()
                },
                BundleManifestEntry {
                    crc: 0,
                    ..valid.clone()
                },
                BundleManifestEntry {
                    mod_path: format!("{runtime}/user/mods/bundles/example.bundle"),
                    ..valid.clone()
                },
                BundleManifestEntry {
                    mod_path: "../outside/example.bundle".into(),
                    ..valid.clone()
                },
                BundleManifestEntry {
                    file_name: "../example.bundle".into(),
                    ..valid.clone()
                },
                BundleManifestEntry {
                    file_name: "other.bundle".into(),
                    ..valid.clone()
                },
            ] {
                assert!(inventory_from_manifest(&dirs, vec![bad]).is_err());
            }
            std::fs::remove_file(&published).unwrap();
            assert!(inventory_from_manifest(&dirs, vec![valid]).is_err());
            assert!(
                !dirs.headless_upper(1).exists(),
                "inventory failure must not seed a client"
            );
        }
    }
}
