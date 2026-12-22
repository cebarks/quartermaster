//! Read-only certification inputs. No locks, migrations, credentials or client writes.
use super::*;
use crate::{container::ContainerManager, db::Database};
use parking_lot::Mutex;

pub(crate) struct Source<'a> {
    pub dirs: &'a QumaDirs,
    pub db: &'a Mutex<Database>,
    pub spt: &'a SptClient,
    pub server_container: Option<&'a str>,
    pub manager: &'a ContainerManager,
    #[cfg(test)]
    pub observation_counter: Option<std::sync::Arc<std::sync::atomic::AtomicUsize>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Boot {
    pub id: String,
    pub started_at: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub(crate) enum OwnerKey {
    Mod(i64),
    Addon(i64),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct OwnerMetadata {
    pub forge_id: Option<i64>,
    pub forge_version_id: Option<i64>,
    pub name: String,
    pub slug: Option<String>,
    pub version: String,
    pub installed_at: String,
    pub updated_at: Option<String>,
    pub source: Option<String>,
    pub source_url: Option<String>,
    pub guid: Option<String>,
    pub mod_version_constraint: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct OwnerFact {
    pub parent: Option<OwnerKey>,
    pub enabled: bool,
    pub group: Option<i64>,
    pub excluded: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct TrackedFact {
    pub id: i64,
    pub path: String,
    pub owner: OwnerKey,
    pub hash: Option<String>,
    pub size: Option<i64>,
    pub pending: bool,
    pub source: String,
}

pub(crate) type Dependency = (
    i64,
    Option<i64>,
    Option<i64>,
    Option<String>,
    Option<String>,
);

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RetirementEvidence {
    pub lineage: String,
    pub path: String,
    pub sha256: String,
    pub sealed_revision: i64,
    pub role: String,
    pub reason: String,
}

/// Owned metadata, captured before filtering client roles. Prior locators and
/// sealed removals are explicit evidence inputs; absence never manufactures one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Facts {
    pub owners: BTreeMap<OwnerKey, OwnerFact>,
    pub owner_metadata: BTreeMap<OwnerKey, OwnerMetadata>,
    pub groups: BTreeMap<i64, (String, String, String, bool)>,
    pub tracked: Vec<TrackedFact>,
    pub history_interval: Option<(String, i64, i64)>,
    pub prior_owner_metadata: BTreeMap<OwnerKey, OwnerMetadata>,
    pub prior_owners: BTreeMap<OwnerKey, OwnerFact>,
    pub prior_tracked: BTreeMap<PathBuf, TrackedFact>,
    pub dependencies: Vec<Dependency>,
    pub previous: BTreeMap<PathBuf, String>,
    pub previous_roles: BTreeMap<PathBuf, String>,
    pub sealed_removals: BTreeMap<PathBuf, String>,
    pub retirement_evidence: Vec<RetirementEvidence>,
}

/// Caller owns the single encompassing transaction (also usable by the later stamp reader).
pub(crate) fn load_in_snapshot(db: &Database) -> Result<Facts> {
    let group_rows = db.list_groups()?;
    let groups: BTreeMap<_, _> = group_rows
        .iter()
        .map(|g| (g.id, g.exclude_headless))
        .collect();
    let group_metadata = group_rows
        .into_iter()
        .map(|g| (g.id, (g.name, g.slug, g.tier, g.exclude_headless)))
        .collect();
    let mut owners = BTreeMap::new();
    let mut owner_metadata = BTreeMap::new();
    for m in db.list_mods()? {
        let excluded = match m.group_id {
            Some(id) => *groups.get(&id).context("orphaned mod group membership")?,
            None => false,
        };
        owner_metadata.insert(
            OwnerKey::Mod(m.id),
            OwnerMetadata {
                forge_id: m.forge_mod_id,
                forge_version_id: m.forge_version_id,
                name: m.name.clone(),
                slug: m.slug.clone(),
                version: m.version.clone(),
                installed_at: m.installed_at.clone(),
                updated_at: m.updated_at.clone(),
                source: Some(m.source.clone()),
                source_url: m.source_url.clone(),
                guid: m.guid.clone(),
                mod_version_constraint: None,
            },
        );
        owners.insert(
            OwnerKey::Mod(m.id),
            OwnerFact {
                parent: None,
                enabled: !m.disabled,
                group: m.group_id,
                excluded,
            },
        );
    }
    for a in db.list_addons()? {
        let parent = OwnerKey::Mod(a.parent_mod_id);
        let p = owners.get(&parent).context("orphaned addon parent")?;
        owner_metadata.insert(
            OwnerKey::Addon(a.id),
            OwnerMetadata {
                forge_id: Some(a.forge_addon_id),
                forge_version_id: Some(a.forge_version_id),
                name: a.name.clone(),
                slug: a.slug.clone(),
                version: a.version.clone(),
                installed_at: a.installed_at.clone(),
                updated_at: a.updated_at.clone(),
                source: None,
                source_url: None,
                guid: None,
                mod_version_constraint: a.mod_version_constraint.clone(),
            },
        );
        owners.insert(
            OwnerKey::Addon(a.id),
            OwnerFact {
                parent: Some(parent),
                enabled: !a.disabled,
                group: p.group,
                excluded: p.excluded,
            },
        );
    }
    let mut tracked = Vec::new();
    for f in db.get_all_tracked_files()? {
        let owner = match (f.mod_id, f.addon_id) {
            (Some(id), None) => OwnerKey::Mod(id),
            (None, Some(id)) => OwnerKey::Addon(id),
            _ => bail!("ambiguous file ownership"),
        };
        anyhow::ensure!(owners.contains_key(&owner), "orphaned file owner");
        tracked.push(TrackedFact {
            id: f.id,
            path: f.file_path,
            owner,
            hash: f.file_hash,
            size: f.file_size,
            pending: f.legacy_pending,
            source: f.source,
        });
    }
    tracked.sort_by_key(|f| f.id);
    let mut dependencies: Vec<_> = db
        .get_all_dependencies()?
        .into_iter()
        .map(|d| {
            (
                d.mod_id,
                d.depends_on_mod_id,
                d.depends_on_forge_id,
                d.depends_on_name,
                d.version_constraint,
            )
        })
        .collect();
    dependencies.sort();
    for (owner, dependency, ..) in &dependencies {
        anyhow::ensure!(
            owners.contains_key(&OwnerKey::Mod(*owner)),
            "orphaned dependency owner"
        );
        if let Some(id) = dependency {
            anyhow::ensure!(
                owners.contains_key(&OwnerKey::Mod(*id)),
                "orphaned dependency target"
            );
        }
    }
    Ok(Facts {
        owners,
        owner_metadata,
        groups: group_metadata,
        tracked,
        dependencies,
        history_interval: None,
        prior_owner_metadata: BTreeMap::new(),
        prior_owners: BTreeMap::new(),
        prior_tracked: BTreeMap::new(),
        previous: BTreeMap::new(),
        previous_roles: BTreeMap::new(),
        sealed_removals: BTreeMap::new(),
        retirement_evidence: Vec::new(),
    })
}

impl Facts {
    pub(crate) fn load(db: &Database) -> Result<Self> {
        let tx = db.begin_transaction()?;
        let facts = load_in_snapshot(db)?;
        tx.commit()?;
        Ok(facts)
    }

    pub(crate) fn policy(&self) -> Result<PolicySnapshot> {
        PolicySnapshot::from_facts(self, true)
    }

    pub(crate) fn same_metadata(&self, other: &Self) -> bool {
        self.owners == other.owners
            && self.owner_metadata == other.owner_metadata
            && self.groups == other.groups
            && self.tracked == other.tracked
            && self.dependencies == other.dependencies
    }

    pub(crate) fn enabled(&self, row: &TrackedFact) -> bool {
        let owner = &self.owners[&row.owner];
        owner.enabled
            && owner
                .parent
                .is_none_or(|parent| self.owners[&parent].enabled)
    }

    pub(crate) fn included(&self, row: &TrackedFact) -> bool {
        let owner = &self.owners[&row.owner];
        self.enabled(row) && !owner.excluded
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Role {
    Plugin,
    Patcher,
    Managed,
    Bundle,
    Default,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Availability {
    Include,
    Exclude,
    Unavailable,
    Removed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Witness {
    pub source: PathBuf,
    pub layer: usize,
    pub identity: crate::spt::scoped::PublicationIdentity,
    pub sha256: String,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct BundleFact {
    pub mod_path: String,
    pub key: String,
    pub crc32: u32,
    pub size: u64,
    pub sha256: String,
    pub source: PathBuf,
    pub layer: usize,
    pub contributors: BTreeSet<PathBuf>,
}

pub(crate) struct Observation {
    pub facts: Facts,
    pub layout: String,
    pub spt_version: String,
    pub eft_version: String,
    pub root_identities: Vec<(usize, Option<crate::spt::scoped::PublicationIdentity>)>,
    pub boot: Boot,
    pub loaded: BTreeMap<String, serde_json::Value>,
    pub declarations: Vec<BundleFact>,
    pub responses: [Vec<crate::spt::server::BundleManifestEntry>; 2],
    pub roles: BTreeMap<PathBuf, Role>,
    pub availability: BTreeMap<PathBuf, Availability>,
    pub witnesses: Vec<Witness>,
    pub complete: bool,
    pub missing_keys: Vec<String>,
    pub unavailable: Vec<String>,
    pub launch_eligible: bool,
    pub inventory: PreparationInventory,
    pub defaults: BTreeMap<PathBuf, PublishedFile>,
}

impl Observation {
    /// Defaults remain separate from the future lower; the existing private
    /// diagnostic still checks their seed-only destination behavior.
    pub(crate) fn diagnostic_inventory(&self) -> PreparationInventory {
        let mut inventory = self.inventory.clone();
        inventory.files.extend(self.defaults.clone());
        inventory
    }
}

pub(crate) fn verify_server_binding(
    info: &bollard::models::ContainerInspectResponse,
    dirs: &QumaDirs,
) -> Result<()> {
    let labels = info
        .config
        .as_ref()
        .and_then(|config| config.labels.as_ref());
    anyhow::ensure!(
        labels.is_none_or(|labels| !labels.contains_key("quma.client.index")
            && labels
                .get("quma.managed-by")
                .is_none_or(|role| role != "quartermaster-clients")),
        "publication unavailable: configured SPT server has client-role evidence"
    );
    let expected = crate::cli::setup::create_container_opts(dirs, "")
        .volumes
        .into_iter()
        .find(|volume| volume.container_path == "/opt/server")
        .context("publication unavailable: server setup has no installation binding")?
        .host_path;
    let overlaps = |destination: &str| {
        destination == "/"
            || destination == "/opt"
            || destination == "/opt/server"
            || destination.starts_with("/opt/server/")
    };
    let mut server_bind = false;
    for bind in info
        .host_config
        .as_ref()
        .and_then(|host| host.binds.as_ref())
        .into_iter()
        .flatten()
    {
        let parts: Vec<_> = bind.split(':').collect();
        anyhow::ensure!(
            (2..=3).contains(&parts.len()),
            "publication unavailable: malformed server binding"
        );
        anyhow::ensure!(
            !parts[1].starts_with("/opt/tarkov"),
            "publication unavailable: client game binding on SPT server"
        );
        if overlaps(parts[1]) {
            anyhow::ensure!(
                !server_bind && parts[1] == "/opt/server" && Path::new(parts[0]) == expected,
                "publication unavailable: SPT server binding does not identify this installation"
            );
            anyhow::ensure!(
                parts
                    .get(2)
                    .is_none_or(|options| options.split(',').all(|option| matches!(
                        option,
                        "rw" | "Z" | "z" | "rprivate" | "rbind" | "nosuid" | "nodev" | "noexec"
                    ))),
                "publication unavailable: unsupported or read-only server binding"
            );
            server_bind = true;
        }
    }
    anyhow::ensure!(
        server_bind,
        "publication unavailable: missing installation SPT server binding"
    );
    let mut resolved = false;
    for mount in info.mounts.iter().flatten() {
        let destination = mount
            .destination
            .as_deref()
            .context("publication unavailable: unknown mount destination")?;
        anyhow::ensure!(
            !destination.starts_with("/opt/tarkov"),
            "publication unavailable: resolved client game binding"
        );
        if overlaps(destination) {
            anyhow::ensure!(
                !resolved
                    && destination == "/opt/server"
                    && mount.typ.as_deref() == Some("bind")
                    && mount
                        .source
                        .as_deref()
                        .is_some_and(|source| Path::new(source) == expected)
                    && mount.rw == Some(true),
                "publication unavailable: contradictory resolved server binding"
            );
            resolved = true;
        }
    }
    Ok(())
}

pub(crate) async fn boot(src: &Source<'_>) -> Result<Boot> {
    let name = src
        .server_container
        .context("publication unavailable: no managed SPT server configured")?;
    let info = src
        .manager
        .inspect(name)
        .await
        .context("publication unavailable: cannot inspect managed SPT server")?;
    let managed = info
        .config
        .as_ref()
        .and_then(|c| c.labels.as_ref())
        .and_then(|labels| labels.get("managed-by"))
        .is_some_and(|v| v == "quma");
    anyhow::ensure!(
        managed,
        "publication unavailable: SPT server is not managed by Quartermaster"
    );
    verify_server_binding(&info, src.dirs)?;
    let id = info
        .id
        .filter(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()))
        .context("publication unavailable: missing full SPT server identity")?;
    let state = info
        .state
        .context("publication unavailable: missing SPT server state")?;
    anyhow::ensure!(
        state.running == Some(true)
            && state.paused != Some(true)
            && state.restarting != Some(true)
            && state.dead != Some(true)
            && state.oom_killed != Some(true)
            && state.pid.is_none_or(|pid| pid > 0)
            && state
                .status
                .as_ref()
                .is_some_and(|status| status.to_string() == "running"),
        "publication unavailable: SPT server has no ready running boot"
    );
    let started_at = crate::container::filter_started_at(state.started_at)
        .context("publication unavailable: missing SPT server boot identity")?;
    anyhow::ensure!(
        chrono::DateTime::parse_from_rfc3339(&started_at).is_ok_and(|time| time.timestamp() > 0),
        "publication unavailable: invalid SPT server boot identity"
    );
    Ok(Boot { id, started_at })
}

fn normalize(
    manifest: &[crate::spt::server::BundleManifestEntry],
) -> Result<BTreeSet<(String, String, u32, u64)>> {
    let mut set = BTreeSet::new();
    let mut sources = BTreeSet::new();
    let mut keys = BTreeSet::new();
    for entry in manifest {
        bundle_paths(crate::spt::layout::RuntimeLayout::Current, entry)?;
        portable(&entry.mod_path)?;
        portable(&entry.file_name)?;
        anyhow::ensure!(
            sources.insert((
                entry.mod_path.to_lowercase(),
                entry.file_name.to_lowercase()
            )) && keys.insert(entry.file_name.to_lowercase()),
            "duplicate or conflicting bundle inventory"
        );
        set.insert((
            entry.mod_path.clone(),
            entry.file_name.clone(),
            entry.crc,
            entry.size,
        ));
    }
    Ok(set)
}

pub(crate) fn portable(name: &str) -> Result<PathBuf> {
    let path = exact_name(name)?;
    anyhow::ensure!(
        crate::convoy::portable_publication_path(name),
        "nonportable publication path"
    );
    Ok(path)
}

pub(super) fn validate_namespace<'a>(paths: impl Iterator<Item = &'a Path>) -> Result<()> {
    let mut prefixes = BTreeMap::new();
    let paths: Vec<_> = paths.collect();
    let leaves: BTreeSet<_> = paths
        .iter()
        .map(|p| p.to_string_lossy().to_lowercase())
        .collect();
    for path in paths {
        for prefix in path.ancestors().filter(|p| !p.as_os_str().is_empty()) {
            let folded = prefix.to_string_lossy().to_lowercase();
            if let Some(previous) = prefixes.insert(folded, prefix.to_owned()) {
                anyhow::ensure!(previous == prefix, "portable publication directory alias");
            }
        }
        for ancestor in path.ancestors().skip(1) {
            anyhow::ensure!(
                !leaves.contains(&ancestor.to_string_lossy().to_lowercase()),
                "conflicting publication ancestor"
            );
        }
    }
    Ok(())
}

pub(crate) fn locator_role(path: &Path) -> &'static str {
    if path.starts_with("BepInEx/plugins") {
        "plugin"
    } else if path.starts_with("BepInEx/patchers") {
        "patcher"
    } else if path.starts_with("BepInEx/config") {
        "config"
    } else if path.starts_with("EscapeFromTarkov_Data/Managed") {
        "managed"
    } else if path
        .extension()
        .is_some_and(|extension| extension == "bundle")
    {
        "bundle"
    } else {
        "non-client"
    }
}

pub(crate) fn role(path: &Path) -> Result<Option<Role>> {
    if path.starts_with("BepInEx/plugins") && path.components().count() > 2 {
        return Ok(Some(Role::Plugin));
    }
    if path.starts_with("BepInEx/patchers") && path.components().count() > 2 {
        return Ok(Some(Role::Patcher));
    }
    if path.starts_with("BepInEx/config") && path.components().count() > 2 {
        return Ok(Some(Role::Default));
    }
    let name = path.to_str().context("non-UTF8 publication path")?;
    if path.starts_with("EscapeFromTarkov_Data/Managed")
        && path.components().count() == 3
        && name.ends_with(".dll")
    {
        return Ok(Some(Role::Managed));
    }
    anyhow::ensure!(
        crate::spt::layout::is_server_path(name),
        "unsupported tracked client payload: {name}"
    );
    Ok(None)
}

pub(super) fn verify_tracked(file: &TrackedFact, digests: &FileDigests) -> Result<()> {
    anyhow::ensure!(
        !file.pending,
        "tracked source has pending recorded baseline"
    );
    let hash = file
        .hash
        .as_deref()
        .filter(|h| canonical_xxh3_128(h))
        .context("tracked source requires canonical XXH3-128 baseline")?;
    anyhow::ensure!(
        file.size.and_then(|s| u64::try_from(s).ok()) == Some(digests.size) && hash == digests.xxh3,
        "tracked source fails recorded hash/size verification"
    );
    Ok(())
}

fn checked_claims(facts: &Facts) -> Result<BTreeMap<PathBuf, Vec<&TrackedFact>>> {
    let mut claims: BTreeMap<PathBuf, Vec<&TrackedFact>> = BTreeMap::new();
    let mut aliases = BTreeMap::new();
    for row in &facts.tracked {
        let path = portable(&row.path)?;
        role(&path)?;
        if let Some(previous) = aliases.insert(row.path.to_lowercase(), path.clone()) {
            anyhow::ensure!(previous == path, "portable tracked path alias");
        }
        let peers = claims.entry(path).or_default();
        if let Some(peer) = peers.first() {
            anyhow::ensure!(
                facts.enabled(peer) == facts.enabled(row)
                    && facts.included(peer) == facts.included(row)
                    && peer.hash == row.hash
                    && peer.size == row.size
                    && peer.pending == row.pending
                    && peer.source == row.source,
                "conflicting owners for tracked publication path"
            );
        }
        peers.push(row);
    }
    for (path, digest) in facts.previous.iter().chain(facts.sealed_removals.iter()) {
        portable(path.to_str().context("non-UTF8 historical locator")?)?;
        anyhow::ensure!(
            digest.len() == 64
                && digest
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
            "invalid historical source SHA-256"
        );
    }
    for (path, digest) in &facts.sealed_removals {
        anyhow::ensure!(
            facts
                .previous
                .get(path)
                .is_none_or(|previous| previous == digest),
            "inconsistent historical removal hashes"
        );
        anyhow::ensure!(
            !claims.get(path).is_some_and(|rows| facts.enabled(rows[0])),
            "sealed removal conflicts with enabled tracked source"
        );
    }
    validate_namespace(
        claims
            .keys()
            .chain(facts.previous.keys())
            .chain(facts.sealed_removals.keys())
            .map(PathBuf::as_path),
    )?;
    Ok(claims)
}

/// A tombstone suppresses only the exact retired bytes, never a replacement.
pub(super) fn removal_witness(
    layers: &LayeredFiles,
    facts: &Facts,
    path: &Path,
    client: bool,
) -> Result<Option<Witness>> {
    let expected = facts
        .sealed_removals
        .get(path)
        .context("missing sealed removal evidence")?;
    anyhow::ensure!(
        facts
            .previous
            .get(path)
            .is_none_or(|previous| previous == expected),
        "inconsistent historical removal hashes"
    );
    let Some((layer, mut file)) = layers.read_exact_source(path, client)? else {
        return Ok(None);
    };
    let identity = crate::spt::scoped::PublicationIdentity::from_file(&file)?;
    if !client && path.file_name().is_some_and(|name| name == "bundles.json") {
        crate::convoy::declared_bundle_keys(&mut file)?;
    }
    let digests = digest_file(file.try_clone()?)?;
    anyhow::ensure!(
        digests.sha256 == *expected
            && identity == crate::spt::scoped::PublicationIdentity::from_file(&file)?,
        "retired source replacement requires verification"
    );
    Ok(Some(Witness {
        source: path.to_owned(),
        layer,
        identity,
        sha256: digests.sha256,
    }))
}

struct Projection {
    inventory: PreparationInventory,
    defaults: BTreeMap<PathBuf, PublishedFile>,
    roles: BTreeMap<PathBuf, Role>,
    availability: BTreeMap<PathBuf, Availability>,
    witnesses: Vec<Witness>,
    unavailable: Vec<String>,
}

fn project(
    layers: &LayeredFiles,
    facts: &Facts,
    bundles: &[BundleFact],
    runtime: &str,
) -> Result<Projection> {
    let claims = checked_claims(facts)?;
    let mut paths = BTreeSet::new();
    for folder in ["BepInEx/plugins", "BepInEx/patchers", "BepInEx/config"] {
        paths.extend(
            layers
                .visible_metadata_files(Path::new(folder))?
                .into_keys(),
        );
    }
    for path in claims
        .keys()
        .chain(facts.previous.keys())
        .chain(facts.sealed_removals.keys())
    {
        if role(path)?.is_some() {
            paths.insert(path.clone());
        }
    }
    validate_namespace(
        claims
            .keys()
            .chain(facts.previous.keys())
            .chain(facts.sealed_removals.keys())
            .chain(paths.iter())
            .chain(bundles.iter().map(|bundle| &bundle.source))
            .chain(bundles.iter().flat_map(|bundle| bundle.contributors.iter()))
            .map(PathBuf::as_path),
    )?;
    let mut result = Projection {
        inventory: PreparationInventory {
            files: BTreeMap::new(),
            identity: String::new(),
        },
        defaults: BTreeMap::new(),
        roles: BTreeMap::new(),
        availability: BTreeMap::new(),
        witnesses: super::declarations::witnesses(layers, facts)?,
        unavailable: Vec::new(),
    };
    let mut aliases = BTreeMap::new();
    for path in paths {
        let name = path.to_str().context("non-UTF8 publication path")?;
        portable(name)?;
        let kind = role(&path)?.context("unsupported discovered client payload")?;
        if let Some(previous) = aliases.insert(name.to_lowercase(), path.clone()) {
            anyhow::ensure!(previous == path, "portable publication path alias");
        }
        result.roles.insert(path.clone(), kind);
        if facts.sealed_removals.contains_key(&path) {
            if let Some(witness) = removal_witness(layers, facts, &path, true)? {
                result.witnesses.push(witness);
            }
            result.availability.insert(path, Availability::Removed);
            continue;
        }
        let tracked = claims.get(&path).and_then(|rows| rows.first()).copied();
        if tracked.is_some_and(|row| !facts.enabled(row)) {
            result.availability.insert(path, Availability::Exclude);
            continue;
        }
        anyhow::ensure!(
            kind != Role::Managed || tracked.is_some(),
            "Managed source requires a current tracked claim"
        );
        let Some((layer, file)) = layers.read_exact_source(&path, true)? else {
            result
                .availability
                .insert(path.clone(), Availability::Unavailable);
            result
                .unavailable
                .push(format!("missing enabled source {}", path.display()));
            continue;
        };
        let identity = crate::spt::scoped::PublicationIdentity::from_file(&file)?;
        let digests = digest_file(file.try_clone()?)?;
        anyhow::ensure!(
            identity == crate::spt::scoped::PublicationIdentity::from_file(&file)?,
            "publication changed while hashing"
        );
        if let Some(row) = tracked {
            verify_tracked(row, &digests)?;
        }
        result
            .availability
            .insert(path.clone(), Availability::Include);
        result.witnesses.push(Witness {
            source: path.clone(),
            layer,
            identity,
            sha256: digests.sha256.clone(),
        });
        if tracked.is_some_and(|row| !facts.included(row)) {
            result.availability.insert(path, Availability::Exclude);
            continue;
        }
        let published = PublishedFile {
            source: path.clone(),
            digest: digests.sha256,
            size: digests.size,
            crc: None,
        };
        if kind == Role::Default {
            result.defaults.insert(path, published);
        } else {
            result.inventory.files.insert(path, published);
        }
    }
    for bundle in bundles {
        let destination = Path::new(runtime)
            .join("user/cache/bundles")
            .join(format!("{:08X}", bundle.crc32))
            .join(&bundle.key);
        result.roles.insert(destination.clone(), Role::Bundle);
        result
            .availability
            .insert(destination.clone(), Availability::Include);
        anyhow::ensure!(
            !result.inventory.files.contains_key(&destination),
            "conflicting bundle destination"
        );
        let (layer, file) = layers
            .read_exact_source(&bundle.source, false)?
            .context("missing declared bundle")?;
        let identity = crate::spt::scoped::PublicationIdentity::from_file(&file)?;
        let digests = digest_file(file.try_clone()?)?;
        anyhow::ensure!(
            digests.sha256 == bundle.sha256
                && digests.size == bundle.size
                && digests.crc == bundle.crc32
                && identity == crate::spt::scoped::PublicationIdentity::from_file(&file)?,
            "declared bundle changed during capture"
        );
        result.witnesses.push(Witness {
            source: bundle.source.clone(),
            layer,
            identity,
            sha256: bundle.sha256.clone(),
        });
        result.inventory.files.insert(
            destination,
            PublishedFile {
                source: bundle.source.clone(),
                digest: bundle.sha256.clone(),
                size: bundle.size,
                crc: Some(bundle.crc32),
            },
        );
    }
    let mut witnessed: BTreeSet<_> = result.witnesses.iter().map(|w| w.source.clone()).collect();
    for (source, previous_hash) in &facts.previous {
        if !witnessed.contains(source) {
            let suppressed = claims
                .get(source)
                .is_some_and(|rows| !facts.enabled(rows[0]));
            anyhow::ensure!(
                suppressed || facts.sealed_removals.get(source) == Some(previous_hash),
                "previously certified source disappeared without removal evidence"
            );
        }
    }
    for source in facts.sealed_removals.keys() {
        if !witnessed.contains(source) {
            if let Some(witness) = removal_witness(layers, facts, source, role(source)?.is_some())?
            {
                witnessed.insert(source.clone());
                result.witnesses.push(witness);
            }
        }
        result
            .availability
            .insert(source.clone(), Availability::Removed);
    }
    validate_namespace(result.roles.keys().map(PathBuf::as_path))?;
    let mut identity = Sha256::new();
    for (path, file) in result.inventory.files.iter().chain(result.defaults.iter()) {
        identity.update(path.as_os_str().as_encoded_bytes());
        identity.update([0]);
        identity.update(file.digest.as_bytes());
        identity.update(file.size.to_le_bytes());
    }
    result.inventory.identity = format!("{:x}", identity.finalize());
    Ok(result)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn b1_input_compatible_owner_claims_only() {
        let db = Database::open_in_memory().unwrap();
        let a = db
            .insert_mod(None, None, "A", None, "1", "local", None, None)
            .unwrap();
        let b = db
            .insert_mod(None, None, "B", None, "1", "local", None, None)
            .unwrap();
        db.insert_file(
            a,
            "BepInEx/plugins/Shared.dll",
            Some("00000000000000000000000000000000"),
            Some(1),
        )
        .unwrap();
        let mut facts = Facts::load(&db).unwrap();
        // The DB currently has unique paths; merged future evidence must retain
        // compatible contributors and reject contradictory ownership too.
        let mut peer = facts.tracked[0].clone();
        peer.owner = OwnerKey::Mod(b);
        peer.id += 1;
        facts.tracked.push(peer);
        assert_eq!(
            checked_claims(&facts)
                .unwrap()
                .values()
                .next()
                .unwrap()
                .len(),
            2
        );
        facts.owners.get_mut(&OwnerKey::Mod(b)).unwrap().excluded = true;
        assert!(checked_claims(&facts).is_err());
        facts.owners.get_mut(&OwnerKey::Mod(b)).unwrap().excluded = false;
        facts.tracked[1].pending = true;
        assert!(checked_claims(&facts).is_err());
    }

    #[test]
    fn b1_input_orphan_and_transaction_capture() {
        let db = Database::open_in_memory().unwrap();
        let id = db
            .insert_mod(None, None, "Owner", None, "1", "local", None, None)
            .unwrap();
        db.insert_file(id, "SPT_Runtime/user/mods/Owner/bundles.json", None, None)
            .unwrap();
        let tx = db.begin_transaction().unwrap();
        let facts = load_in_snapshot(&db).unwrap();
        assert_eq!(facts.tracked.len(), 1);
        assert!(facts
            .policy()
            .unwrap()
            .managed_dependencies()
            .next()
            .is_none());
        tx.commit().unwrap();
        db.conn()
            .pragma_update(None, "foreign_keys", false)
            .unwrap();
        db.conn()
            .execute("DELETE FROM installed_mods WHERE id = ?1", [id])
            .unwrap();
        assert!(Facts::load(&db)
            .unwrap_err()
            .to_string()
            .contains("orphaned file owner"));
    }
}

/// Two independent declaration scans and full live manifests fence one immutable
/// owned metadata snapshot. No database mutex crosses an await or payload read.
pub(crate) async fn observe(src: &Source<'_>, facts: Facts) -> Result<Observation> {
    observe_retained(src, facts, None).await
}

pub(crate) async fn observe_retained(
    src: &Source<'_>,
    facts: Facts,
    transition: Option<std::sync::Arc<crate::server_transition::TransitionGuard>>,
) -> Result<Observation> {
    anyhow::ensure!(
        facts.same_metadata(&Facts::load(&src.db.lock())?),
        "publication metadata changed before observation"
    );
    checked_claims(&facts)?;
    #[cfg(test)]
    if let Some(counter) = &src.observation_counter {
        counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }
    let dirs = src.dirs.clone();
    let retained_transition = transition.clone();
    let layers = tokio::task::spawn_blocking(move || {
        let _retained_transition = retained_transition;
        LayeredFiles::open(&dirs)
    })
    .await??;
    let before_boot = boot(src).await?;
    let loaded: BTreeMap<_, _> = src.spt.loaded_server_mods().await?.into_iter().collect();
    let mut first = src.spt.bundle_manifest().await?;
    first.sort();
    let first_set = normalize(&first)?;
    let dirs = src.dirs.clone();
    let owned = facts.clone();
    let retained_transition = transition.clone();
    let (layers, declarations, projection) = tokio::task::spawn_blocking(move || {
        let _retained_transition = retained_transition;
        layers.verify_identity()?;
        let declarations = super::declarations::expected_bundles(&layers, &owned)?;
        let runtime = crate::spt::layout::detect_layout(&dirs.spt_server)?.directory();
        let projection = project(&layers, &owned, &declarations, runtime)?;
        Ok::<_, anyhow::Error>((layers, declarations, projection))
    })
    .await??;
    let mut second = src.spt.bundle_manifest().await?;
    second.sort();
    let second_set = normalize(&second)?;
    let owned = facts.clone();
    let dirs = src.dirs.clone();
    let retained_transition = transition.clone();
    let (declarations, projection, layers, layout, spt_version, eft_version, root_identities) =
        tokio::task::spawn_blocking(move || {
            let _retained_transition = retained_transition;
            layers.verify_identity()?;
            #[cfg(test)]
            crate::headless::exclusions::test_support::b1_revalidation_barrier(&dirs.root);
            let after = super::declarations::expected_bundles(&layers, &owned)?;
            anyhow::ensure!(
                declarations == after,
                "bundle declarations or bytes changed during observation"
            );
            let runtime = crate::spt::layout::detect_layout(&dirs.spt_server)?.directory();
            let confirmed = project(&layers, &owned, &after, runtime)?;
            anyhow::ensure!(
                projection.witnesses == confirmed.witnesses
                    && projection.roles == confirmed.roles
                    && projection.availability == confirmed.availability,
                "publication namespace changed during observation"
            );
            layers.verify_identity()?;
            let layout = layers.runtime_layout().directory().to_owned();
            let versions = crate::spt::detect::read_spt_version(&dirs.spt_server)?;
            let root_identities = layers.root_identities()?;
            Ok::<_, anyhow::Error>((
                after,
                projection,
                layers,
                layout,
                versions.spt_version,
                versions.tarkov_version,
                root_identities,
            ))
        })
        .await??;
    let after_loaded: BTreeMap<_, _> = src.spt.loaded_server_mods().await?.into_iter().collect();
    anyhow::ensure!(
        loaded == after_loaded && before_boot == boot(src).await?,
        "publication boot or loaded mod set changed"
    );
    anyhow::ensure!(
        facts.same_metadata(&Facts::load(&src.db.lock())?),
        "publication metadata changed during observation"
    );
    let retained_transition = transition.clone();
    tokio::task::spawn_blocking(move || {
        let _retained_transition = retained_transition;
        layers.verify_identity()
    })
    .await??;
    let expected: BTreeSet<_> = declarations
        .iter()
        .map(|b| (b.mod_path.clone(), b.key.clone(), b.crc32, b.size))
        .collect();
    let missing_keys: BTreeSet<_> = expected
        .difference(&first_set)
        .chain(expected.difference(&second_set))
        .map(|b| b.1.clone())
        .collect();
    let mut unavailable = projection.unavailable;
    if first_set != second_set {
        unavailable.push("live bundle manifests changed during observation".into());
    }
    if !first_set.is_subset(&expected) || !second_set.is_subset(&expected) {
        unavailable.push("live bundle manifest contains undeclared or conflicting bundles".into());
    }
    let complete = unavailable.is_empty() && missing_keys.is_empty();
    let launch_eligible = complete
        && [
            "BepInEx/plugins/Fika/Fika.Core.dll",
            "BepInEx/plugins/Fika/Fika.Headless.dll",
        ]
        .iter()
        .all(|path| projection.inventory.files.contains_key(Path::new(path)));
    Ok(Observation {
        facts,
        layout,
        spt_version,
        eft_version,
        root_identities,
        boot: before_boot,
        loaded,
        declarations,
        responses: [first, second],
        roles: projection.roles,
        availability: projection.availability,
        witnesses: projection.witnesses,
        complete,
        missing_keys: missing_keys.into_iter().collect(),
        unavailable,
        launch_eligible,
        inventory: projection.inventory,
        defaults: projection.defaults,
    })
}
